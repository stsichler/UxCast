//! Legacy pairing (`/pair-setup`, `/pair-verify`), PIN pairing
//! (`/pair-setup-pin`) and the open-mode key.
//!
//! pair-setup exchanges Ed25519 public keys. pair-verify runs an X25519 key
//! exchange; both sides sign `own X25519 key ‖ peer X25519 key` and send the
//! signature AES-128-CTR encrypted with a key derived from the shared secret.
//! UxPlay's open mode (`-open`) derives the stream key from that secret
//! alone, without FairPlay.
//!
//! This keeps others from listening only if the receiver's Ed25519 key is the
//! right one: see `trust.rs`. PIN pairing (UxPlay `-pin`) transfers that key
//! protected by the PIN which the receiver shows.

use aes::Aes128;
use aes_gcm::AesGcm;
use aes_gcm::aead::array::typenum::U16;
use aes_gcm::aead::{Aead, KeyInit};
use anyhow::{Context, Result, bail};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha512};
use x25519_dalek::{PublicKey, StaticSecret};

use super::plist::{self, Dictionary, Value};
use super::rtsp::{BINARY_PLIST, OCTET_STREAM, Rtsp};
use super::{from_plist, random, srp};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;
type Aes128Gcm16 = AesGcm<Aes128, U16>;

const TAG: usize = 16;
/// RTSP status for a wrong PIN.
const AUTHENTICATION_FAILURE: u16 = 470;

/// Result of a successful pair-verify.
pub struct Paired {
    /// X25519 shared secret.
    pub shared_secret: [u8; 32],
}

/// Ask for the receiver's Ed25519 key. Anybody can send any key: only
/// [`verify`] proves that the receiver owns it.
pub fn receiver_key(rtsp: &mut Rtsp, own: &SigningKey) -> Result<[u8; 32]> {
    let own = own.verifying_key().to_bytes();
    let r = rtsp.request("POST", "/pair-setup", Some(OCTET_STREAM), &own)?;
    r.body
        .as_slice()
        .try_into()
        .context("pair-setup: unexpected response size")
}

/// Agree on a secret with the owner of `receiver_key`. `None`: the receiver
/// does not know our key and wants PIN pairing first.
pub fn verify(
    rtsp: &mut Rtsp,
    own: &SigningKey,
    receiver_key: &[u8; 32],
) -> Result<Option<Paired>> {
    let x = StaticSecret::from(random());
    let x_public = PublicKey::from(&x).to_bytes();
    let mut msg = vec![1, 0, 0, 0];
    msg.extend_from_slice(&x_public);
    msg.extend_from_slice(&own.verifying_key().to_bytes());
    let r = rtsp.request("POST", "/pair-verify", Some(OCTET_STREAM), &msg)?;
    if r.body.is_empty() {
        return Ok(None);
    }
    if r.body.len() != 96 {
        bail!("pair-verify: unexpected response size {}", r.body.len());
    }
    let server_x: [u8; 32] = r.body[..32].try_into().unwrap();
    let shared_secret = x.diffie_hellman(&PublicKey::from(server_x)).to_bytes();

    let mut cipher = verify_cipher(&shared_secret);
    let mut server_sig: [u8; 64] = r.body[32..].try_into().unwrap();
    cipher.apply_keystream(&mut server_sig);
    let server_key =
        VerifyingKey::from_bytes(receiver_key).context("pair-setup: invalid receiver key")?;
    server_key
        .verify(
            &[server_x, x_public].concat(),
            &Signature::from_bytes(&server_sig),
        )
        .context("pair-verify: bad receiver signature")?;

    let mut sig = own.sign(&[x_public, server_x].concat()).to_bytes();
    cipher.apply_keystream(&mut sig);
    let mut msg = vec![0, 0, 0, 0];
    msg.extend_from_slice(&sig);
    rtsp.request("POST", "/pair-verify", Some(OCTET_STREAM), &msg)?;
    Ok(Some(Paired { shared_secret }))
}

/// Make the receiver show a PIN.
pub fn show_pin(rtsp: &mut Rtsp) -> Result<()> {
    rtsp.request("POST", "/pair-pin-start", None, &[])?;
    Ok(())
}

/// Pair with the PIN the receiver shows; returns the receiver's key, which is
/// then certain. `None`: wrong PIN. `user` is our device id.
pub fn pair_with_pin(
    rtsp: &mut Rtsp,
    own: &SigningKey,
    user: &str,
    pin: &str,
) -> Result<Option<[u8; 32]>> {
    let mut step = |values: Vec<(&str, Value)>| -> Result<Option<Dictionary>> {
        let d: Dictionary = values.into_iter().map(|(k, v)| (k.into(), v)).collect();
        let r = rtsp.send(
            "POST",
            "/pair-setup-pin",
            Some(BINARY_PLIST),
            &plist::write(d),
        )?;
        match r.status {
            200 => Ok(Some(from_plist(&r.body).context("PIN pairing")?)),
            AUTHENTICATION_FAILURE => Ok(None),
            _ => bail!("PIN pairing: receiver answered {} {}", r.status, r.reason),
        }
    };
    let Some(challenge) = step(vec![("method", "pin".into()), ("user", user.into())])? else {
        bail!("PIN pairing: receiver refuses to start");
    };
    let answer = srp::answer(
        user,
        pin,
        data(&challenge, "salt")?,
        data(&challenge, "pk")?,
        &random(),
    )?;
    let Some(reply) = step(vec![
        ("pk", Value::Data(answer.public)),
        ("proof", Value::Data(answer.proof.to_vec())),
    ])?
    else {
        return Ok(None);
    };
    if data(&reply, "proof")? != answer.expected_reply {
        bail!("PIN pairing: the receiver does not know the PIN, it may be an impostor");
    }
    let (epk, tag) = seal(
        &answer.session_key,
        Side::Sender,
        &own.verifying_key().to_bytes(),
    );
    let Some(reply) = step(vec![
        ("epk", Value::Data(epk)),
        ("authTag", Value::Data(tag)),
    ])?
    else {
        bail!("PIN pairing: receiver did not accept our key");
    };
    let (epk, tag) = (data(&reply, "epk")?, data(&reply, "authTag")?);
    open(&answer.session_key, Side::Receiver, epk, tag).map(Some)
}

fn data<'a>(d: &'a Dictionary, key: &str) -> Result<&'a [u8]> {
    d.get(key)
        .and_then(Value::as_data)
        .with_context(|| format!("PIN pairing: no {key} in reply"))
}

/// Who encrypted a key; decides on the nonce.
#[derive(Clone, Copy)]
enum Side {
    Sender = 1,
    Receiver = 2,
}

fn pin_cipher(session_key: &[u8; 40], side: Side) -> (Aes128Gcm16, [u8; 16]) {
    let key = sha512_16(b"Pair-Setup-AES-Key", session_key);
    let mut nonce = sha512_16(b"Pair-Setup-AES-IV", session_key);
    nonce[15] = nonce[15].wrapping_add(side as u8);
    (Aes128Gcm16::new(&key.into()), nonce)
}

/// Encrypt an Ed25519 key; returns ciphertext and tag.
fn seal(session_key: &[u8; 40], side: Side, key: &[u8; 32]) -> (Vec<u8>, Vec<u8>) {
    let (cipher, nonce) = pin_cipher(session_key, side);
    let mut out = cipher
        .encrypt(&nonce.into(), key.as_slice())
        .expect("32 bytes are not too long");
    let tag = out.split_off(out.len() - TAG);
    (out, tag)
}

fn open(session_key: &[u8; 40], side: Side, epk: &[u8], tag: &[u8]) -> Result<[u8; 32]> {
    let (cipher, nonce) = pin_cipher(session_key, side);
    cipher
        .decrypt(&nonce.into(), [epk, tag].concat().as_slice())
        .ok()
        .and_then(|k| k.try_into().ok())
        .context("PIN pairing: the receiver's key was tampered with")
}

/// Whether the key is the one UxPlay computes from its device id when started
/// without `-key`. The id is public, so anybody can compute the private key.
pub fn is_guessable(receiver_key: &[u8; 32], device_id: &str) -> bool {
    [
        device_id.to_string(),
        device_id.to_ascii_lowercase(),
        device_id.to_ascii_uppercase(),
    ]
    .iter()
    .any(|id| {
        let hash = Sha512::new()
            .chain_update(b"UxPlay-Persistent-Not-Secure-Public-Key")
            .chain_update(id)
            .finalize();
        let seed: [u8; 32] = hash[..32].try_into().unwrap();
        SigningKey::from_bytes(&seed).verifying_key().to_bytes() == *receiver_key
    })
}

fn sha512_16(label: &[u8], secret: &[u8]) -> [u8; 16] {
    let hash = Sha512::new()
        .chain_update(label)
        .chain_update(secret)
        .finalize();
    hash[..16].try_into().unwrap()
}

fn verify_cipher(shared_secret: &[u8; 32]) -> Aes128Ctr {
    let key = sha512_16(b"Pair-Verify-AES-Key", shared_secret);
    let iv = sha512_16(b"Pair-Verify-AES-IV", shared_secret);
    Aes128Ctr::new_from_slices(&key, &iv).expect("16-byte key and iv")
}

/// Session AES key in UxPlay's open mode.
pub fn open_mode_key(shared_secret: &[u8; 32]) -> [u8; 16] {
    sha512_16(b"UxPlay-Open-Key", shared_secret)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// The receiver's side of pair-verify, step 1: the 96-byte reply to `msg`,
    /// signed with `key`.
    pub fn verify_reply(key: &SigningKey, msg: &[u8]) -> Vec<u8> {
        let peer: [u8; 32] = msg[4..36].try_into().unwrap();
        let x = StaticSecret::from(random());
        let own = PublicKey::from(&x).to_bytes();
        let secret = x.diffie_hellman(&PublicKey::from(peer)).to_bytes();
        let mut sig = key.sign(&[own, peer].concat()).to_bytes();
        verify_cipher(&secret).apply_keystream(&mut sig);
        [own.as_slice(), &sig].concat()
    }

    // reference values computed with Python hashlib / cryptography
    #[test]
    fn key_derivations() {
        let secret: [u8; 32] = std::array::from_fn(|i| i as u8);
        assert_eq!(
            hex(&open_mode_key(&secret)),
            "7599b617af55e5f0c3afed12fe0cb518"
        );
        assert_eq!(
            hex(&sha512_16(b"Pair-Verify-AES-Key", &secret)),
            "7ab12dc7046bf4a66df7fcd627142ba1"
        );
        let mut block = [0u8; 16];
        verify_cipher(&secret).apply_keystream(&mut block);
        assert_eq!(hex(&block), "cee447115c4131af68db0486d99d7972");
    }

    #[test]
    fn exchanged_keys_are_protected() {
        let (session, key) = ([3; 40], [4; 32]);
        let (epk, tag) = seal(&session, Side::Receiver, &key);
        assert_eq!(open(&session, Side::Receiver, &epk, &tag).unwrap(), key);
        assert!(open(&[5; 40], Side::Receiver, &epk, &tag).is_err());
        assert!(open(&session, Side::Sender, &epk, &tag).is_err());
        let mut changed = epk.clone();
        changed[0] ^= 1;
        assert!(open(&session, Side::Receiver, &changed, &tag).is_err());
        assert!(open(&session, Side::Receiver, &epk, &[]).is_err());
    }

    #[test]
    fn guessable_key() {
        // computed with Python from the device id, as UxPlay does it
        assert!(is_guessable(&GUESSABLE, "0a:1b:2c:3d:4e:5f"));
        assert!(is_guessable(&GUESSABLE, "0A:1B:2C:3D:4E:5F"));
        assert!(!is_guessable(&GUESSABLE, "0a:1b:2c:3d:4e:60"));
        assert!(!is_guessable(&[1; 32], "0a:1b:2c:3d:4e:5f"));
    }

    const GUESSABLE: [u8; 32] = [
        0x3e, 0xf2, 0x7e, 0x79, 0x85, 0xd9, 0xd7, 0xa6, 0x83, 0x70, 0x5c, 0x98, 0x45, 0x70, 0x05,
        0xb8, 0x6f, 0x3a, 0xfe, 0x71, 0xf0, 0x0e, 0x88, 0x22, 0xe9, 0x72, 0x54, 0x6b, 0x73, 0xfe,
        0xa6, 0x46,
    ];
}
