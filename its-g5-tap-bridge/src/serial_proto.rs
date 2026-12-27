use prost::Message;

use crate::error::{Result, MAX_PROTOBUF_SIZE};
use crate::its_proto::{FromBoard, ToBoard};

const MAGIC_1: u8 = 0xBE;
const MAGIC_2: u8 = 0xEF;

/// Encode a `ToBoard` protobuf message into a framed wire-format buffer:
/// `[0xBE, 0xEF, u32 LE length, protobuf bytes]`.
pub fn encode_to_board(msg: &ToBoard) -> Vec<u8> {
    let pb_data = msg.encode_to_vec();
    let mut frame = Vec::with_capacity(2 + 4 + pb_data.len());
    frame.push(MAGIC_1);
    frame.push(MAGIC_2);
    frame.extend_from_slice(&(pb_data.len() as u32).to_le_bytes());
    frame.extend_from_slice(&pb_data);
    frame
}

/// State machine for decoding framed protobuf messages from a byte stream.
///
/// Matches the C implementation in `src/serial_protocol.c`:
/// searches for the `0xBE 0xEF` magic marker, reads a 4-byte LE length,
/// then collects that many bytes of protobuf payload. Handles false sync
/// (only first magic byte matches), invalid lengths, and partial frames.
pub struct FrameDecoder {
    state: RxState,
    expected_len: u32,
    bytes_read: u32,
    pb_buf: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RxState {
    Sync1,
    Sync2,
    Length,
    Data,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            state: RxState::Sync1,
            expected_len: 0,
            bytes_read: 0,
            pb_buf: Vec::new(),
        }
    }

    /// Feed raw bytes into the decoder. Returns all complete `FromBoard`
    /// messages parsed so far. Partial data is buffered internally; invalid
    /// lengths are skipped so the decoder resynchronizes on the next frame.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<FromBoard>> {
        let mut msgs = Vec::new();

        for &byte in data {
            match self.state {
                RxState::Sync1 => {
                    if byte == MAGIC_1 {
                        self.state = RxState::Sync2;
                    }
                }
                RxState::Sync2 => {
                    if byte == MAGIC_2 {
                        self.state = RxState::Length;
                        self.expected_len = 0;
                        self.bytes_read = 0;
                    } else {
                        self.state = RxState::Sync1;
                    }
                }
                RxState::Length => {
                    self.expected_len |= (byte as u32) << (self.bytes_read * 8);
                    self.bytes_read += 1;
                    if self.bytes_read >= 4 {
                        self.bytes_read = 0;
                        if self.expected_len == 0 || self.expected_len > MAX_PROTOBUF_SIZE {
                            self.state = RxState::Sync1;
                        } else {
                            self.pb_buf = vec![0u8; self.expected_len as usize];
                            self.state = RxState::Data;
                        }
                    }
                }
                RxState::Data => {
                    self.pb_buf[self.bytes_read as usize] = byte;
                    self.bytes_read += 1;
                    if self.bytes_read >= self.expected_len {
                        msgs.push(FromBoard::decode(self.pb_buf.as_slice())?);
                        self.state = RxState::Sync1;
                    }
                }
            }
        }

        Ok(msgs)
    }
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::its_proto::{from_board::Msg, Heartbeat};

    fn heartbeat(seq: u32) -> FromBoard {
        FromBoard {
            msg: Some(Msg::Heartbeat(Heartbeat {
                hb_seq: seq,
                ..Default::default()
            })),
        }
    }

    fn framed(pb: &[u8]) -> Vec<u8> {
        let mut wire = vec![MAGIC_1, MAGIC_2];
        wire.extend_from_slice(&(pb.len() as u32).to_le_bytes());
        wire.extend_from_slice(pb);
        wire
    }

    #[test]
    fn decodes_frame_fed_one_byte_at_a_time() {
        let mut decoder = FrameDecoder::new();
        let mut msgs = Vec::new();
        for byte in framed(&heartbeat(7).encode_to_vec()) {
            msgs.extend(decoder.push(&[byte]).expect("frame decodes"));
        }
        assert_eq!(msgs.len(), 1);
        match &msgs[0].msg {
            Some(Msg::Heartbeat(hb)) => assert_eq!(hb.hb_seq, 7),
            _ => panic!("expected a heartbeat"),
        }
    }

    #[test]
    fn resyncs_after_bad_length() {
        let mut decoder = FrameDecoder::new();
        let mut data = vec![MAGIC_1, MAGIC_2, 0x00, 0x00, 0x00, 0x00];
        data.extend(framed(&heartbeat(9).encode_to_vec()));
        let msgs = decoder
            .push(&data)
            .expect("valid frame after bad header decodes");
        assert_eq!(msgs.len(), 1);
        match &msgs[0].msg {
            Some(Msg::Heartbeat(hb)) => assert_eq!(hb.hb_seq, 9),
            _ => panic!("expected a heartbeat"),
        }
    }

    #[test]
    fn rejects_bad_payload() {
        let mut decoder = FrameDecoder::new();
        assert!(decoder.push(&framed(&[0xff; 3])).is_err());
    }
}
