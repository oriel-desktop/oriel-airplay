//! oriel-airplay: casts a screen of the desktop to a big screen.
//!
//! [`service`] is the one task that holds it together, and [`ipc`] the
//! socket the interface reaches it on. A cast ([`cast`]) is three things
//! beside it: [`capture`] gets the picture from the compositor, [`encode`]
//! makes H.264 of it, and [`airplay`] sends that to a receiver, with the
//! sound [`audio`] reads.

pub mod airplay;
pub mod audio;
pub mod capture;
pub mod cast;
pub mod discovery;
pub mod encode;
pub mod fairplay;
pub mod inhibit;
pub mod ipc;
pub mod service;
pub mod settings;
