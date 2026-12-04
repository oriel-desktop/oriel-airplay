//! FairPlay's part in AirPlay: how sender and receiver come to share the
//! key that everything after it is encrypted with.
//!
//! The sender makes up a key, and sends it wrapped in the 72 bytes called
//! `ekey`. The receiver unwraps it with a key of the session, which it
//! works out from the 164 bytes sent in the second `fp-setup`. The sums
//! are in `vendor/playfair`, written for receivers: to wrap a key is to
//! run the end of its unwrapping backwards.
//!
//! Those 164 bytes are not what an Apple device would send, which takes
//! a part of FairPlay nobody has published for senders that are not
//! Apple's. They are made up. UxPlay and RPiPlay keep them without looking
//! and it works there, but a receiver that checks them will not have it.

use std::os::raw::c_int;

use rand::RngCore;

type Schedule = [[u32; 4]; 11];

unsafe extern "C" {
    static mut default_sap: [u8; 280];
    fn generate_session_key(old_sap: *mut u8, message: *mut u8, session_key: *mut u8);
    fn generate_key_schedule(key_material: *mut u8, schedule: *mut [u32; 4]);
    fn cycle(block: *mut u8, schedule: *mut [u32; 4]);
    fn z_xor(input: *mut u8, output: *mut u8, blocks: c_int);
    fn x_xor(input: *mut u8, output: *mut u8, blocks: c_int);
    #[cfg(test)]
    fn playfair_decrypt(message: *mut u8, cipher: *mut u8, key: *mut u8);
}

/// Where in `ekey` what matters lies: the key, masked, and what masks it.
const MASKED: usize = 16;
const MASK: usize = 56;

/// The first `fp-setup`: says which of the four modes to go on in.
pub fn first_message(mode: u8) -> [u8; 16] {
    let mut message = *b"FPLY\x03\x01\x01\x00\x00\x00\x00\x04\x02\x00\x00\xbb";
    message[14] = mode;
    message
}

/// The second `fp-setup`. The receiver answers with its last 20 bytes.
pub fn second_message(mode: u8) -> [u8; 164] {
    let mut message = [0; 164];
    rand::thread_rng().fill_bytes(&mut message[16..]);
    message[..12].copy_from_slice(b"FPLY\x03\x01\x03\x00\x00\x00\x00\x98");
    message[12] = mode;
    message
}

/// Wraps `key` so that a receiver that was sent `message` unwraps it.
pub fn wrap_key(message: &[u8; 164], key: &[u8; 16]) -> [u8; 72] {
    let mut ekey = [0; 72];
    ekey[..12].copy_from_slice(b"FPLY\x01\x02\x01\x00\x00\x00\x00\x3c");
    ekey[32..36].copy_from_slice(&[0, 0, 0, 16]);
    rand::thread_rng().fill_bytes(&mut ekey[MASK..]);

    let mut message = *message;
    let mut session_key = [0u8; 16];
    let mut schedule: Schedule = [[0; 4]; 11];
    let mut mask = [0u8; 16];
    let mut masked = *key;
    // SAFETY: each of these reads and writes the sizes given here, as
    // `playfair_decrypt` calls them; nothing is kept past the call, and
    // `default_sap` is only read.
    unsafe {
        generate_session_key(
            std::ptr::addr_of_mut!(default_sap).cast(),
            message.as_mut_ptr(),
            session_key.as_mut_ptr(),
        );
        generate_key_schedule(session_key.as_mut_ptr(), schedule.as_mut_ptr());
        z_xor(ekey[MASK..].as_mut_ptr(), mask.as_mut_ptr(), 1);
        cycle(mask.as_mut_ptr(), schedule.as_mut_ptr());
        // What unwraps it masks with these last, so they are undone first.
        z_xor(masked.as_mut_ptr(), masked.as_mut_ptr(), 1);
        x_xor(masked.as_mut_ptr(), masked.as_mut_ptr(), 1);
    }
    for (to, (key, mask)) in ekey[MASKED..].iter_mut().zip(masked.iter().zip(&mask)) {
        *to = key ^ mask;
    }
    ekey
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receiver_unwraps_what_is_wrapped() {
        for mode in 0..4 {
            let mut message = second_message(mode);
            let key = *b"sixteen byte key";
            let mut ekey = wrap_key(&message, &key);
            let mut unwrapped = [0u8; 16];
            // SAFETY: the sizes are the ones it takes.
            unsafe {
                playfair_decrypt(
                    message.as_mut_ptr(),
                    ekey.as_mut_ptr(),
                    unwrapped.as_mut_ptr(),
                );
            }
            assert_eq!(unwrapped, key, "mode {mode}");
        }
    }
}
