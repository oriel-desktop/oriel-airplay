//! The older way of pairing, which Apple's HomeKit way came after: two
//! keys are shown, and each side proves it holds its own. No PIN is
//! involved, so it does not say who the other is; what it yields is the
//! secret that goes into the key of the stream.

use std::io::{Error, ErrorKind, Result};

use aes::Aes128;
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use sha2::{Digest, Sha512};
use x25519_dalek::{EphemeralSecret, PublicKey};

use super::digest::WantsPassword;
use super::rtsp::{Answer, OCTETS, Rtsp};

type Cipher = ctr::Ctr128BE<Aes128>;

/// Fails unless a step of pairing went through. Turned down for want of
/// a password is its own failure, which someone can do something about.
fn step(what: &str, answer: &Answer) -> Result<()> {
    match answer.status {
        _ if answer.ok() => Ok(()),
        401 => Err(WantsPassword::error()),
        status => Err(refused(&format!("{what}: {status}"))),
    }
}

fn refused(what: &str) -> Error {
    Error::new(ErrorKind::PermissionDenied, what.to_owned())
}

/// The first 16 bytes of the hash of a name and the shared secret.
fn derive(name: &str, secret: &[u8; 32]) -> [u8; 16] {
    let hash = Sha512::new().chain_update(name).chain_update(secret);
    hash.finalize()[..16].try_into().expect("it is long enough")
}

/// What both sides encrypt their signatures with. It is one stream: the
/// receiver's signature takes the first 64 bytes, and ours the next.
fn cipher(secret: &[u8; 32]) -> Cipher {
    let key = derive("Pair-Verify-AES-Key", secret);
    let iv = derive("Pair-Verify-AES-IV", secret);
    Cipher::new(&key.into(), &iv.into())
}

/// Checks the receiver's signature, and makes ours.
fn signatures(
    ours: &SigningKey,
    theirs: &VerifyingKey,
    (our_key, their_key): (&[u8; 32], &[u8; 32]),
    secret: &[u8; 32],
    their_signature: &[u8],
) -> Result<[u8; 64]> {
    let mut cipher = cipher(secret);
    let mut signature: [u8; 64] = their_signature
        .try_into()
        .map_err(|_| refused("the receiver's signature is the wrong size"))?;
    cipher.apply_keystream(&mut signature);
    let said = [&their_key[..], &our_key[..]].concat();
    theirs
        .verify(&said, &Signature::from_bytes(&signature))
        .map_err(|_| refused("the receiver's signature is wrong"))?;
    let said = [&our_key[..], &their_key[..]].concat();
    let mut signature = ours.sign(&said).to_bytes();
    cipher.apply_keystream(&mut signature);
    Ok(signature)
}

/// Pairs, and answers the secret the two sides now share.
pub async fn pair(rtsp: &mut Rtsp, identity: &SigningKey) -> Result<[u8; 32]> {
    let public = identity.verifying_key().to_bytes();
    let answer = rtsp
        .ask("POST", "/pair-setup", Some(OCTETS), &[], &public)
        .await?;
    step("pair-setup", &answer)?;
    let theirs: [u8; 32] = answer.body[..]
        .try_into()
        .map_err(|_| refused("the receiver's key is the wrong size"))?;
    let theirs =
        VerifyingKey::from_bytes(&theirs).map_err(|_| refused("the receiver's key is no key"))?;

    let exchange = EphemeralSecret::random_from_rng(OsRng);
    let our_key = PublicKey::from(&exchange);
    let mut hello = vec![1, 0, 0, 0];
    hello.extend_from_slice(our_key.as_bytes());
    hello.extend_from_slice(&public);
    let answer = rtsp
        .ask("POST", "/pair-verify", Some(OCTETS), &[], &hello)
        .await?;
    step("pair-verify", &answer)?;
    if answer.body.len() != 96 {
        return Err(refused("pair-verify: an answer of the wrong size"));
    }
    let their_key: [u8; 32] = answer.body[..32]
        .try_into()
        .expect("the length was checked");
    let secret = *exchange
        .diffie_hellman(&PublicKey::from(their_key))
        .as_bytes();
    let signature = signatures(
        identity,
        &theirs,
        (our_key.as_bytes(), &their_key),
        &secret,
        &answer.body[32..],
    )?;
    let mut proof = vec![0, 0, 0, 0];
    proof.extend_from_slice(&signature);
    let answer = rtsp
        .ask("POST", "/pair-verify", Some(OCTETS), &[], &proof)
        .await?;
    step("pair-verify", &answer)?;
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays the receiver's part, as UxPlay's `pairing.c` does.
    #[test]
    fn both_sides_prove_themselves() {
        let ours = SigningKey::generate(&mut OsRng);
        let theirs = SigningKey::generate(&mut OsRng);
        let (our_key, their_key) = ([1u8; 32], [2u8; 32]);
        let secret = [3u8; 32];

        let mut receiver = cipher(&secret);
        let said = [&their_key[..], &our_key[..]].concat();
        let mut sent = theirs.sign(&said).to_bytes();
        receiver.apply_keystream(&mut sent);

        let keys = (&our_key, &their_key);
        let verifying = theirs.verifying_key();
        let mut back = signatures(&ours, &verifying, keys, &secret, &sent).unwrap();

        receiver.apply_keystream(&mut back);
        let said = [&our_key[..], &their_key[..]].concat();
        let signature = Signature::from_bytes(&back);
        ours.verifying_key().verify(&said, &signature).unwrap();
    }

    #[test]
    fn a_wrong_signature_is_refused() {
        let ours = SigningKey::generate(&mut OsRng);
        let keys = (&[1u8; 32], &[2u8; 32]);
        let verifying = ours.verifying_key();
        assert!(signatures(&ours, &verifying, keys, &[3; 32], &[0; 64]).is_err());
        assert!(signatures(&ours, &verifying, keys, &[3; 32], &[0; 3]).is_err());
    }
}
