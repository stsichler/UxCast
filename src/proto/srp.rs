//! SRP-6a, client side, as AirPlay's PIN pairing uses it: SHA-1, the 2048-bit
//! group of RFC 5054 and Apple's 40-byte session key.
//!
//! Both sides prove that they know the PIN without revealing it: whoever
//! poses as the receiver can try one PIN per attempt, not all of them offline.

use anyhow::{Result, bail};
use num_bigint::BigUint;
use sha1::{Digest, Sha1};

const N: &[u8] = b"\
AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050\
A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50\
E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B8\
55F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773B\
CA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748\
544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6\
AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB6\
94B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73";
const N_BYTES: usize = 256;
const G: u32 = 2;

/// The client's answer to the receiver's challenge.
pub struct Answer {
    /// Client's public value `A`.
    pub public: Vec<u8>,
    pub proof: [u8; 20],
    /// What a receiver that knows the PIN replies.
    pub expected_reply: [u8; 20],
    pub session_key: [u8; 40],
}

/// Answer the challenge (`salt`, `server_public`) with the PIN. `secret` must
/// be random and used only once.
pub fn answer(
    user: &str,
    pin: &str,
    salt: &[u8],
    server_public: &[u8],
    secret: &[u8; 32],
) -> Result<Answer> {
    let n = BigUint::parse_bytes(N, 16).expect("valid constant");
    let g = BigUint::from(G);
    let a = BigUint::from_bytes_be(secret);
    let b_pub = BigUint::from_bytes_be(server_public);
    let zero = BigUint::ZERO;
    // both checks belong to SRP: such values would make the PIN irrelevant
    if b_pub >= n || b_pub == zero {
        bail!("PIN pairing: invalid value from the receiver");
    }
    let a_pub = g.modpow(&a, &n);
    let u = number(&[&padded(&a_pub), &padded(&b_pub)]);
    if u == zero {
        bail!("PIN pairing: invalid value from the receiver");
    }
    let k = number(&[&padded(&n), &padded(&g)]);
    let salt = BigUint::from_bytes_be(salt).to_bytes_be();
    let login = sha1(&[user.as_bytes(), b":", pin.as_bytes()]);
    let x = number(&[&salt, &login]);

    // (B - k * g^x) ^ (a + u * x)
    let base = (&b_pub + &n - (k * g.modpow(&x, &n)) % &n) % &n;
    let s = base.modpow(&(a + u * x), &n).to_bytes_be();
    let mut session_key = [0; 40];
    session_key[..20].copy_from_slice(&sha1(&[&s, &[0, 0, 0, 0]]));
    session_key[20..].copy_from_slice(&sha1(&[&s, &[0, 0, 0, 1]]));

    let (h_n, h_g) = (sha1(&[&n.to_bytes_be()]), sha1(&[&g.to_bytes_be()]));
    let group: [u8; 20] = std::array::from_fn(|i| h_n[i] ^ h_g[i]);
    let public = a_pub.to_bytes_be();
    let proof = sha1(&[
        &group,
        &sha1(&[user.as_bytes()]),
        &salt,
        &public,
        &b_pub.to_bytes_be(),
        &session_key,
    ]);
    Ok(Answer {
        expected_reply: sha1(&[&public, &proof, &session_key]),
        public,
        proof,
        session_key,
    })
}

fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn number(parts: &[&[u8]]) -> BigUint {
    BigUint::from_bytes_be(&sha1(parts))
}

/// Big-endian with leading zeros, as long as `N`.
fn padded(v: &BigUint) -> Vec<u8> {
    let bytes = v.to_bytes_be();
    let mut out = vec![0; N_BYTES - bytes.len()];
    out.extend_from_slice(&bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The receiver's side: `B` for the private value `b`.
    fn server_public(user: &str, pin: &str, salt: &[u8], b: &[u8; 32]) -> Vec<u8> {
        let n = BigUint::parse_bytes(N, 16).unwrap();
        let g = BigUint::from(G);
        let x = number(&[salt, &sha1(&[user.as_bytes(), b":", pin.as_bytes()])]);
        let k = number(&[&padded(&n), &padded(&g)]);
        let v = g.modpow(&x, &n);
        ((k * v + g.modpow(&BigUint::from_bytes_be(b), &n)) % &n).to_bytes_be()
    }

    /// The receiver's side: the session key, from the client's public value.
    fn server_session_key(
        user: &str,
        pin: &str,
        salt: &[u8],
        b: &[u8; 32],
        client_public: &[u8],
    ) -> [u8; 40] {
        let n = BigUint::parse_bytes(N, 16).unwrap();
        let g = BigUint::from(G);
        let a_pub = BigUint::from_bytes_be(client_public);
        let b_pub = BigUint::from_bytes_be(&server_public(user, pin, salt, b));
        let x = number(&[salt, &sha1(&[user.as_bytes(), b":", pin.as_bytes()])]);
        let u = number(&[&padded(&a_pub), &padded(&b_pub)]);
        let v = g.modpow(&x, &n);
        let s = (a_pub * v.modpow(&u, &n) % &n)
            .modpow(&BigUint::from_bytes_be(b), &n)
            .to_bytes_be();
        let mut key = [0; 40];
        key[..20].copy_from_slice(&sha1(&[&s, &[0, 0, 0, 0]]));
        key[20..].copy_from_slice(&sha1(&[&s, &[0, 0, 0, 1]]));
        key
    }

    const USER: &str = "0A:1B:2C:3D:4E:5F";

    #[test]
    fn both_sides_agree_only_with_the_same_pin() {
        let (salt, a, b) = ([7; 16], [1; 32], [2; 32]);
        let challenge = server_public(USER, "0042", &salt, &b);
        let key = |pin| answer(USER, pin, &salt, &challenge, &a).unwrap();
        let good = key("0042");
        let server = server_session_key(USER, "0042", &salt, &b, &good.public);
        assert_eq!(good.session_key, server);
        assert_ne!(key("0043").session_key, server);
        // computed with Python
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!(hex(&good.proof), "49dacdf9bd5dafe6bc346f7ff03147f06f580db2");
        assert_eq!(
            hex(&good.expected_reply),
            "571dca77b012504deb3d87c737863d3b29baa9ec"
        );
    }

    #[test]
    fn values_that_bypass_the_pin_are_refused() {
        let n = BigUint::parse_bytes(N, 16).unwrap();
        for bad in [vec![0], n.to_bytes_be(), (n * 2u32).to_bytes_be()] {
            assert!(answer(USER, "0042", &[7; 16], &bad, &[1; 32]).is_err());
        }
    }
}
