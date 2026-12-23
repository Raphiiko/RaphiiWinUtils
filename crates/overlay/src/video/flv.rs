//! Reads the H.264 frames of an FLV stream.

use std::io::Read;

use anyhow::{Context, Result, bail, ensure};

const VIDEO_TAG: u8 = 9;
const AVC: u8 = 7;
const START_CODE: [u8; 4] = [0, 0, 0, 1];

pub struct Frame {
    /// NAL units with start codes. A keyframe carries its parameter sets.
    pub data: Vec<u8>,
    pub time_ms: u32,
}

pub struct FlvReader<R> {
    input: R,
    parameter_sets: Vec<u8>,
    length_size: usize,
    started: bool,
}

impl<R: Read> FlvReader<R> {
    pub fn new(mut input: R) -> Result<Self> {
        let mut header = [0; 13];
        input.read_exact(&mut header)?;
        ensure!(header.starts_with(b"FLV"), "The stream is not FLV");
        Ok(Self {
            input,
            parameter_sets: Vec::new(),
            length_size: 4,
            started: false,
        })
    }

    /// The next frame, starting at the first keyframe.
    pub fn next_frame(&mut self) -> Result<Frame> {
        loop {
            let mut header = [0; 11];
            self.input.read_exact(&mut header)?;
            let size = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
            let time_ms = u32::from_be_bytes([header[7], header[4], header[5], header[6]]);
            // The size of the tag follows its body.
            let mut body = vec![0; size + 4];
            self.input.read_exact(&mut body)?;
            body.truncate(size);
            if header[0] != VIDEO_TAG {
                continue;
            }
            let [kind, packet, _, _, _, payload @ ..] = body.as_slice() else {
                continue;
            };
            ensure!(kind & 0x0f == AVC, "The stream is not H.264");
            let key = kind >> 4 == 1;
            match packet {
                0 => self.read_configuration(payload)?,
                1 if self.started || key => {
                    self.started = true;
                    let mut data = if key {
                        self.parameter_sets.clone()
                    } else {
                        Vec::new()
                    };
                    append_units(payload, self.length_size, &mut data)?;
                    return Ok(Frame { data, time_ms });
                }
                _ => {}
            }
        }
    }

    /// Reads an AVCDecoderConfigurationRecord.
    fn read_configuration(&mut self, record: &[u8]) -> Result<()> {
        let [_, _, _, _, length_size, sets @ ..] = record else {
            bail!("The H.264 configuration is too short");
        };
        let mut rest = sets;
        self.length_size = (length_size & 3) as usize + 1;
        self.parameter_sets.clear();
        for count_mask in [0x1f, 0xff] {
            let (count, after) = rest.split_first().context("No parameter set count")?;
            rest = after;
            for _ in 0..count & count_mask {
                rest = append_unit(rest, 2, &mut self.parameter_sets)?;
            }
        }
        Ok(())
    }
}

fn append_units(mut units: &[u8], length_size: usize, out: &mut Vec<u8>) -> Result<()> {
    while !units.is_empty() {
        units = append_unit(units, length_size, out)?;
    }
    Ok(())
}

/// Appends the first length-prefixed unit and returns what follows it.
fn append_unit<'a>(units: &'a [u8], length_size: usize, out: &mut Vec<u8>) -> Result<&'a [u8]> {
    let (length, rest) = units
        .split_at_checked(length_size)
        .context("A NAL unit length is cut off")?;
    let length = length
        .iter()
        .fold(0, |value, byte| value << 8 | *byte as usize);
    let (unit, rest) = rest
        .split_at_checked(length)
        .context("A NAL unit is cut off")?;
    out.extend(START_CODE);
    out.extend(unit);
    Ok(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(kind: u8, time_ms: u32, body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32).to_be_bytes();
        let time = time_ms.to_be_bytes();
        let mut tag = vec![kind, size[1], size[2], size[3]];
        tag.extend([time[1], time[2], time[3], time[0], 0, 0, 0]);
        tag.extend(body);
        tag.extend((body.len() as u32 + 11).to_be_bytes());
        tag
    }

    #[test]
    fn starts_at_the_first_keyframe_with_its_parameter_sets() {
        let mut stream = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
        stream.extend(tag(18, 0, b"metadata"));
        let configuration = [
            0x17, 0, 0, 0, 0, 1, 77, 0, 40, 0xff, 0xe1, 0, 2, 0x67, 1, 1, 0, 2, 0x68, 2,
        ];
        stream.extend(tag(9, 0, &configuration));
        stream.extend(tag(9, 10, &[0x27, 1, 0, 0, 0, 0, 0, 0, 1, 0x41]));
        stream.extend(tag(8, 15, &[0xaf, 1, 9]));
        let key = [0x17, 1, 0, 0, 0, 0, 0, 0, 1, 6, 0, 0, 0, 2, 0x65, 3];
        stream.extend(tag(9, 0x0100_0014, &key));
        stream.extend(tag(9, 0x0100_0046, &[0x27, 1, 0, 0, 0, 0, 0, 0, 1, 0x41]));

        let mut reader = FlvReader::new(stream.as_slice()).unwrap();
        let first = reader.next_frame().unwrap();
        assert_eq!(first.time_ms, 0x0100_0014);
        assert_eq!(
            first.data,
            [
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 6, 0, 0, 0, 1, 0x65, 3
            ]
        );
        assert_eq!(reader.next_frame().unwrap().data, [0, 0, 0, 1, 0x41]);
        assert!(reader.next_frame().is_err());
    }

    #[test]
    fn rejects_a_unit_longer_than_its_packet() {
        assert!(append_units(&[0, 0, 0, 9, 1], 4, &mut Vec::new()).is_err());
    }
}
