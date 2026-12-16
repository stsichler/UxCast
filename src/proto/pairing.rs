//! Legacy pairing (`/pair-setup`, `/pair-verify`) and the open-mode key.
//!
//! pair-setup exchanges Ed25519 public keys. pair-verify runs an X25519 key
//! exchange; both sides sign `own X25519 key ‖ peer X25519 key` and send the
//! signature AES-128-CTR encrypted with a key derived from the shared secret.
//! UxPlay's open mode (`-open`) derives the stream key from that secret
//! alone, without FairPlay.

use aes::Aes128;
use anyhow::{Context, Result, bail};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha512};
use x25519_dalek::{PublicKey, StaticSecret};

use super::random;
use super::rtsp::{OCTET_STREAM, Rtsp};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

/// Result of a successful pair-verify.
pub struct Paired {
    /// X25519 shared secret.
    pub shared_secret: [u8; 32],
}

/// Pair with the receiver. With `expected_key` (TXT `pk`), the receiver
/// must prove it owns that Ed25519 key.
pub fn pair(rtsp: &mut Rtsp, expected_key: Option<&[u8; 32]>) -> Result<Paired> {
    let ed = SigningKey::from_bytes(&random());
    let ed_public = ed.verifying_key().to_bytes();

    let r = rtsp.request("POST", "/pair-setup", Some(OCTET_STREAM), &ed_public)?;
    let server_ed: [u8; 32] = r
        .body
        .as_slice()
        .try_into()
        .context("pair-setup: unexpected response size")?;
    if let Some(k) = expected_key
        && k != &server_ed
    {
        bail!("receiver key does not match its mDNS announcement (pk)");
    }

    let x = StaticSecret::from(random());
    let x_public = PublicKey::from(&x).to_bytes();
    let mut msg = vec![1, 0, 0, 0];
    msg.extend_from_slice(&x_public);
    msg.extend_from_slice(&ed_public);
    let r = rtsp.request("POST", "/pair-verify", Some(OCTET_STREAM), &msg)?;
    if r.body.len() != 96 {
        bail!("pair-verify: unexpected response size {}", r.body.len());
    }
    let server_x: [u8; 32] = r.body[..32].try_into().unwrap();
    let shared_secret = x.diffie_hellman(&PublicKey::from(server_x)).to_bytes();

    let mut cipher = verify_cipher(&shared_secret);
    let mut server_sig: [u8; 64] = r.body[32..].try_into().unwrap();
    cipher.apply_keystream(&mut server_sig);
    let server_key =
        VerifyingKey::from_bytes(&server_ed).context("pair-setup: invalid receiver key")?;
    server_key
        .verify(
            &[server_x, x_public].concat(),
            &Signature::from_bytes(&server_sig),
        )
        .context("pair-verify: bad receiver signature")?;

    let mut sig = ed.sign(&[x_public, server_x].concat()).to_bytes();
    cipher.apply_keystream(&mut sig);
    let mut msg = vec![0, 0, 0, 0];
    msg.extend_from_slice(&sig);
    rtsp.request("POST", "/pair-verify", Some(OCTET_STREAM), &msg)?;
    Ok(Paired { shared_secret })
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
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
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
}
