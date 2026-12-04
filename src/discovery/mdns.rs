//! Seeing AirPlay receivers on the network, through a thread of mdns-sd's
//! own. Only those that say they can show a screen count.

use std::net::IpAddr;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::sync::mpsc;

use super::Device;

const SERVICE_TYPE: &str = "_airplay._tcp.local.";
/// `features` bit: it takes screen mirroring.
const SCREEN: u64 = 1 << 7;

/// What is seen on the network.
#[derive(Debug)]
pub enum Sighting {
    Seen(Device),
    Lost(String),
}

pub struct Mdns {
    daemon: ServiceDaemon,
}

/// `features` as it stands in the record: one number, or two with the low
/// half first.
fn features(text: &str) -> Option<u64> {
    let hex = |part: &str| u32::from_str_radix(part.trim().trim_start_matches("0x"), 16).ok();
    let (low, high) = match text.split_once(',') {
        Some((low, high)) => (hex(low)?, hex(high)?),
        None => (hex(text)?, 0),
    };
    Some(u64::from(high) << 32 | u64::from(low))
}

/// What the full name of a service calls it.
fn name_of(fullname: &str) -> &str {
    fullname
        .strip_suffix(SERVICE_TYPE)
        .map_or(fullname, |name| name.trim_end_matches('.'))
}

impl Mdns {
    pub fn new() -> Result<Self, mdns_sd::Error> {
        Ok(Self {
            daemon: ServiceDaemon::new()?,
        })
    }

    /// Starts looking, telling of what is seen until told to stop.
    pub fn browse(&self, sightings: mpsc::UnboundedSender<Sighting>) -> Result<(), mdns_sd::Error> {
        let events = self.daemon.browse(SERVICE_TYPE)?;
        tokio::spawn(async move {
            while let Ok(event) = events.recv_async().await {
                if let Some(sighting) = read_event(event)
                    && sightings.send(sighting).is_err()
                {
                    return;
                }
            }
        });
        Ok(())
    }

    pub fn stop_browsing(&self) {
        let _ = self.daemon.stop_browse(SERVICE_TYPE);
    }
}

fn read_event(event: ServiceEvent) -> Option<Sighting> {
    match event {
        ServiceEvent::ServiceResolved(service) => {
            let features = features(service.get_property_val_str("features")?)?;
            if features & SCREEN == 0 {
                return None;
            }
            let address = service
                .get_addresses_v4()
                .into_iter()
                .find(|address| !IpAddr::V4(*address).is_loopback())?;
            let text = |key| service.get_property_val_str(key).unwrap_or_default();
            Some(Sighting::Seen(Device {
                id: service.fullname.clone(),
                name: name_of(&service.fullname).to_owned(),
                address: format!("{address}:{}", service.port),
                model: text("model").to_owned(),
                protocols: vec!["airplay"],
                password: text("pw") == "true" || text("pw") == "1",
            }))
        }
        ServiceEvent::ServiceRemoved(_, fullname) => Some(Sighting::Lost(fullname)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_come_in_one_or_two_halves() {
        assert_eq!(features("0x39f7"), Some(0x39f7));
        assert_eq!(features("0x5A7FFEE6,0x1"), Some(0x1_5A7F_FEE6));
        assert_eq!(features("0x5A7FFEE6, 0x0").unwrap() & SCREEN, SCREEN);
        assert_eq!(features("nonsense"), None);
    }

    #[test]
    fn a_name_is_what_comes_before_the_type() {
        assert_eq!(name_of("Living Room._airplay._tcp.local."), "Living Room");
    }
}
