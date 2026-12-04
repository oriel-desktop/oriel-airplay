//! The pieces H.264 comes in. The encoder gives them one after another
//! with start codes between; AirPlay wants them with their lengths before
//! them, and what describes the stream set apart.

const SPS: u8 = 7;
const PPS: u8 = 8;
const SLICE: u8 = 1;
const KEY_SLICE: u8 = 5;

/// The units of a stream with start codes.
pub fn units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 3 <= stream.len() {
        if stream[at..at + 3] == [0, 0, 1] {
            starts.push(at + 3);
            at += 3;
        } else {
            at += 1;
        }
    }
    let mut units = Vec::with_capacity(starts.len());
    for (index, &start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(stream.len(), |next| next - 3);
        // A four-byte start code leaves a zero behind the unit before.
        let mut unit = &stream[start..end];
        if index + 1 < starts.len() {
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
        }
        if !unit.is_empty() {
            units.push(unit);
        }
    }
    units
}

fn kind(unit: &[u8]) -> u8 {
    unit[0] & 0x1f
}

/// The stream's description, if these units have one.
pub fn parameters<'a>(units: &[&'a [u8]]) -> Option<(&'a [u8], &'a [u8])> {
    let find = |wanted| units.iter().copied().find(|unit| kind(unit) == wanted);
    Some((find(SPS)?, find(PPS)?))
}

/// The picture in these units, each with its length before it. Whatever
/// else the encoder put in stays behind: receivers want slices.
pub fn length_prefixed(units: &[&[u8]]) -> Vec<u8> {
    let mut picture = Vec::new();
    let slices = units
        .iter()
        .filter(|unit| matches!(kind(unit), SLICE | KEY_SLICE));
    for unit in slices {
        picture.extend_from_slice(&(unit.len() as u32).to_be_bytes());
        picture.extend_from_slice(unit);
    }
    picture
}

/// An `avcC` record of one SPS and one PPS.
pub fn avc_record(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut record = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    record.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    record.extend_from_slice(sps);
    record.push(1);
    record.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    record.extend_from_slice(pps);
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0, 0, 0, 1, 0x68, 0xee, 0, 0, 1, 0x06, 9, 0, 0, 1,
        0x65, 1, 2, 3,
    ];

    #[test]
    fn units_are_found_with_either_start_code() {
        let found = units(STREAM);
        assert_eq!(found.len(), 4);
        assert_eq!(found[0], [0x67, 0x4d, 0x40, 0x28]);
        assert_eq!(found[1], [0x68, 0xee]);
        assert_eq!(found[3], [0x65, 1, 2, 3]);
    }

    #[test]
    fn a_picture_is_its_slices() {
        let found = units(STREAM);
        assert_eq!(length_prefixed(&found), [0, 0, 0, 4, 0x65, 1, 2, 3]);
    }

    #[test]
    fn the_record_is_as_receivers_read_it() {
        let (sps, pps) = parameters(&units(STREAM)).unwrap();
        let record = avc_record(sps, pps);
        // As UxPlay takes them apart: the SPS from 8, its length at 6, and
        // the PPS's length one past the end of it.
        assert_eq!(
            u16::from_be_bytes([record[6], record[7]]) as usize,
            sps.len()
        );
        assert_eq!(record[8..8 + sps.len()], *sps);
        let at = sps.len() + 9;
        assert_eq!(
            u16::from_be_bytes([record[at], record[at + 1]]) as usize,
            pps.len()
        );
        assert_eq!(record[sps.len() + 11..], *pps);
    }

    #[test]
    fn nothing_comes_of_nothing() {
        assert!(units(&[]).is_empty());
        assert!(parameters(&[]).is_none());
    }
}
