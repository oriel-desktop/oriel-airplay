//! Finding what can be cast to.

pub mod mdns;

use serde::Serialize;

/// A receiver on the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Device {
    /// What it goes by while it is there.
    pub id: String,
    pub name: String,
    /// `ip:port`.
    pub address: String,
    pub model: String,
    pub protocols: Vec<&'static str>,
    /// It wants a password before it takes a cast.
    pub password: bool,
}
