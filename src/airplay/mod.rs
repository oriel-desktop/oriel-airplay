//! The sending end of AirPlay's screen mirroring, as UxPlay calls the
//! "legacy protocol": RTSP on the receiver's port for setting up, one TCP
//! connection for the video, and clocks kept together over NTP.
//!
//! [`session`] goes through all of it in order. Apple TVs of recent years
//! want AirPlay 2's pairing as well, which is not here.

pub mod audio;
pub mod digest;
pub mod mirror;
pub mod ntp;
pub mod pairing;
pub mod rtsp;
pub mod session;
