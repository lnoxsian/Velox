//! Streaming base64 decoder for chunked image payloads.

const INVALID: u8 = 0xFF;

const DECODE: [u8; 256] = {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut table = [INVALID; 256];
    let mut i = 0;
    while i < alphabet.len() {
        table[alphabet[i] as usize] = i as u8;
        i += 1;
    }
    table
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidBase64;

/// Decodes base64 split at arbitrary positions. Padding ends a quantum, so both a single padded
/// stream and individually padded chunks decode correctly.
#[derive(Debug, Default)]
pub struct Base64Decoder {
    acc: u32,
    sextets: u8,
}

impl Base64Decoder {
    pub fn decode_into(&mut self, mut input: &[u8], out: &mut Vec<u8>) -> Result<(), InvalidBase64> {
        out.reserve(input.len() / 4 * 3 + 3);
        loop {
            if self.sextets == 0 {
                input = Self::decode_quads(input, out);
            }
            let Some((&byte, rest)) = input.split_first() else {
                return Ok(());
            };
            input = rest;
            match byte {
                b'=' => self.flush(out)?,
                b'\r' | b'\n' | b' ' | b'\t' => {}
                _ => {
                    let value = DECODE[byte as usize];
                    if value == INVALID {
                        return Err(InvalidBase64);
                    }
                    self.acc = (self.acc << 6) | u32::from(value);
                    self.sextets += 1;
                    if self.sextets == 4 {
                        out.extend_from_slice(&self.acc.to_be_bytes()[1..]);
                        self.acc = 0;
                        self.sextets = 0;
                    }
                }
            }
        }
    }

    /// Emits the bytes of a trailing unpadded quantum.
    pub fn finish(&mut self, out: &mut Vec<u8>) -> Result<(), InvalidBase64> {
        self.flush(out)
    }

    /// Fast path over whole quanta; stops at the first group needing special handling.
    fn decode_quads<'a>(input: &'a [u8], out: &mut Vec<u8>) -> &'a [u8] {
        let mut rest = input;
        while let Some((quad, tail)) = rest.split_first_chunk::<4>() {
            let [a, b, c, d] = quad.map(|byte| DECODE[byte as usize]);
            // Valid sextets never set the two top bits; INVALID sets both.
            if (a | b | c | d) & 0xC0 != 0 {
                break;
            }
            let value =
                (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);
            out.extend_from_slice(&value.to_be_bytes()[1..]);
            rest = tail;
        }
        rest
    }

    fn flush(&mut self, out: &mut Vec<u8>) -> Result<(), InvalidBase64> {
        let (acc, sextets) = (self.acc, self.sextets);
        self.acc = 0;
        self.sextets = 0;
        match sextets {
            0 => {}
            2 => out.push((acc >> 4) as u8),
            3 => out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]),
            _ => return Err(InvalidBase64),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::clipboard::base64_encode;

    #[test]
    fn decodes_every_length_at_every_split() {
        for len in 0..20u8 {
            let data: Vec<u8> = (0..len).map(|i| i.wrapping_mul(37) ^ 0xA5).collect();
            let encoded = base64_encode(&data);
            let unpadded = encoded.trim_end_matches('=');
            for text in [encoded.as_str(), unpadded] {
                for split in 0..=text.len() {
                    let mut decoder = Base64Decoder::default();
                    let mut out = Vec::new();
                    decoder.decode_into(&text.as_bytes()[..split], &mut out).unwrap();
                    decoder.decode_into(&text.as_bytes()[split..], &mut out).unwrap();
                    decoder.finish(&mut out).unwrap();
                    assert_eq!(out, data, "len {len} split {split}");
                }
            }
        }
    }

    #[test]
    fn accepts_individually_padded_chunks_and_rejects_garbage() {
        let mut out = Vec::new();
        let mut decoder = Base64Decoder::default();
        decoder.decode_into(b"QQ==", &mut out).unwrap();
        decoder.decode_into(b"QkM=", &mut out).unwrap();
        decoder.finish(&mut out).unwrap();
        assert_eq!(out, b"ABC");

        assert!(Base64Decoder::default().decode_into(b"QU*D", &mut out).is_err());
        assert!(Base64Decoder::default().decode_into(b"Q===", &mut out).is_err());
    }
}
