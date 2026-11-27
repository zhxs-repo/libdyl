//! IEC 61937（S/PDIF）封帧：把容器里的压缩音频包变成 WASAPI/AAudio
//! passthrough 需要的 data-burst。
//!
//! 规则与 FFmpeg `libavformat/spdifenc.c` 一致：Pa/Pb 固定 0xF872/0x4E1F，
//! Pc 是 data-type（高位放 bitstream mode 等附加信息），Pd 是长度码，
//! 之后是按 16-bit 交换字节的载荷与补零，整帧长度固定为 `pkt_offset`。
//! 目前支持 AC3、EAC3 与 DTS Core(BE)；DTS-HD/TrueHD 等复杂封装不猜，
//! 返回 `NotSupported` 让上层回退 PCM 并告警。

use dyl_core::{DylError, Result};

use crate::AudioCodecId;

const SYNCWORD1: u16 = 0xF872;
const SYNCWORD2: u16 = 0x4E1F;
const BURST_HEADER_SIZE: usize = 8;
const AC3_PKT_OFFSET: usize = 1536 * 4;
const EAC3_PKT_OFFSET: usize = 24576;

/// EAC3 的实际数据长度以字节计，AC3/DTS 以比特计。
fn be16(data: &[u8]) -> u16 {
    u16::from_be_bytes([data[0], data[1]])
}

fn be24(data: &[u8]) -> u32 {
    u32::from_be_bytes([0, data[0], data[1], data[2]])
}

fn bswap16_payload(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let pairs = data.len() / 2;
    for i in 0..pairs {
        out.push(data[i * 2 + 1]);
        out.push(data[i * 2]);
    }
    if data.len() % 2 == 1 {
        // 奇数尾字节按 MSB 对齐，FFmpeg 里是 `last_byte << 8` 后按 little-endian 写出
        out.push(0);
        out.push(data[data.len() - 1]);
    }
    out
}

fn assemble(
    data_type: u16,
    length_code: u16,
    payload: &[u8],
    pkt_offset: usize,
) -> Result<Vec<u8>> {
    let used = BURST_HEADER_SIZE + payload.len();
    if payload.len() > pkt_offset.saturating_sub(BURST_HEADER_SIZE) {
        return Err(DylError::InvalidArgument(format!(
            "IEC 61937 payload too large: {} > {}",
            payload.len(),
            pkt_offset - BURST_HEADER_SIZE
        )));
    }
    let mut out = Vec::with_capacity(pkt_offset);
    for word in [SYNCWORD1, SYNCWORD2, data_type, length_code] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(payload);
    out.resize(pkt_offset, 0);
    debug_assert_eq!(out.len(), used + (pkt_offset - used));
    Ok(out)
}

/// 增量封帧器：EAC3 需要把若干帧合成一个 burst，AC3/DTS 每包即一帧。
#[derive(Debug, Default)]
pub struct Iec61937Framer {
    pending: Vec<u8>,
    pending_frames: usize,
    repeat: usize,
}

impl Iec61937Framer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空未凑满的 EAC3 burst（seek / 换轨后调用）。
    pub fn reset(&mut self) {
        self.pending.clear();
        self.pending_frames = 0;
        self.repeat = 0;
    }

    /// 返回 `None` 表示还需要更多输入包才能组成完整 burst。
    pub fn frame(&mut self, codec: AudioCodecId, packet: &[u8]) -> Result<Option<Vec<u8>>> {
        match codec {
            AudioCodecId::Ac3 => Ok(Some(self.ac3(packet)?)),
            AudioCodecId::Eac3 => self.eac3(packet),
            AudioCodecId::Dts => Ok(Some(self.dts(packet)?)),
            _ => Err(DylError::NotSupported(format!(
                "IEC 61937 passthrough does not support {codec:?}"
            ))),
        }
    }

    fn ac3(&self, packet: &[u8]) -> Result<Vec<u8>> {
        if packet.len() < 6 {
            return Err(DylError::InvalidArgument("AC3 frame too short".into()));
        }
        let bitstream_mode = packet[5] & 0x7;
        let data_type = 0x01u16 | ((bitstream_mode as u16) << 8);
        let length_code = ((packet.len().div_ceil(2) * 2) as u16).wrapping_mul(8);
        assemble(
            data_type,
            length_code,
            &bswap16_payload(packet),
            AC3_PKT_OFFSET,
        )
    }

    fn eac3(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>> {
        if packet.len() < 6 {
            return Err(DylError::InvalidArgument("EAC3 frame too short".into()));
        }
        if self.repeat == 0 {
            let bsid = packet[5] >> 3;
            let fscod = packet[4] & 0xC0;
            self.repeat = if bsid > 10 && fscod != 0xC0 {
                let numblkscod = (packet[4] & 0x30) >> 4;
                [6usize, 3, 2, 1]
                    .get(numblkscod as usize)
                    .copied()
                    .unwrap_or(1)
            } else {
                1
            };
        }
        self.pending.extend_from_slice(packet);
        self.pending_frames += 1;
        if self.pending_frames < self.repeat {
            return Ok(None);
        }

        let payload = std::mem::take(&mut self.pending);
        self.pending_frames = 0;
        self.repeat = 0;
        let length_code = payload.len().min(u16::MAX as usize) as u16;
        Ok(Some(assemble(
            0x15,
            length_code,
            &bswap16_payload(&payload),
            EAC3_PKT_OFFSET,
        )?))
    }

    fn dts(&self, packet: &[u8]) -> Result<Vec<u8>> {
        if packet.len() < 9 {
            return Err(DylError::InvalidArgument("DTS frame too short".into()));
        }
        let syncword = u32::from_be_bytes([packet[0], packet[1], packet[2], packet[3]]);
        if syncword != 0x7FFE_8001 {
            return Err(DylError::NotSupported(
                "only big-endian DTS Core frames can be passed through".into(),
            ));
        }
        let blocks = ((be16(&packet[4..6]) >> 2) & 0x7F) as usize + 1;
        let data_type = match blocks {
            16 => 0x0Bu16, // 512 samples
            32 => 0x0C,    // 1024 samples
            64 => 0x0D,    // 2048 samples
            _ => {
                return Err(DylError::NotSupported(format!(
                    "DTS frame with {blocks} samples not supported"
                )))
            }
        };
        let core_size = ((be24(&packet[5..8]) >> 4) & 0x3FFF) as usize + 1;
        let payload_end = core_size.min(packet.len());
        let pkt_offset = blocks << 7;
        assemble(
            data_type,
            (payload_end as u16).wrapping_mul(8),
            &bswap16_payload(&packet[..payload_end]),
            pkt_offset,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac3_burst_has_preamble_swapped_payload_and_fixed_size() {
        let mut packet = vec![0x0Bu8; 256];
        packet[5] = 0x02; // bitstream mode 2
        let frame = Iec61937Framer::new()
            .frame(AudioCodecId::Ac3, &packet)
            .unwrap()
            .unwrap();
        assert_eq!(frame.len(), AC3_PKT_OFFSET);
        assert_eq!(&frame[..2], &SYNCWORD1.to_le_bytes());
        assert_eq!(&frame[2..4], &SYNCWORD2.to_le_bytes());
        assert_eq!(u16::from_le_bytes([frame[4], frame[5]]), 0x0201);
        assert_eq!(u16::from_le_bytes([frame[6], frame[7]]), 256 * 8);
        assert_eq!(&frame[8..10], &[0x0B, 0x0B]);
        assert!(frame[BURST_HEADER_SIZE + 512..].iter().all(|b| *b == 0));
    }

    #[test]
    fn eac3_combines_repeat_frames() {
        let mut framer = Iec61937Framer::new();
        let mut packet = vec![0x12u8; 128];
        packet[4] = 0x00; // fscod != 0xC0
        packet[5] = 0x50; // bsid = 10 → repeat = 1
        let frame = framer
            .frame(AudioCodecId::Eac3, &packet)
            .unwrap()
            .expect("bsid=10 should emit immediately");
        assert_eq!(frame.len(), EAC3_PKT_OFFSET);
        assert_eq!(u16::from_le_bytes([frame[4], frame[5]]), 0x15);
    }

    #[test]
    fn dts_core_burst_uses_block_count() {
        let mut packet = vec![0x11u8; 300];
        packet[..4].copy_from_slice(&0x7FFE_8001u32.to_be_bytes());
        packet[4] = 0x00;
        packet[5] = 0x3C; // blocks = 15 + 1 = 512 samples
        packet[6] = 0x10; // core_size = 257
        packet[7] = 0x00;
        let frame = Iec61937Framer::new()
            .frame(AudioCodecId::Dts, &packet)
            .unwrap()
            .unwrap();
        // blocks=16（每 block 32 samples ⇒ 512 samples），偏移是 blocks<<7
        assert_eq!(frame.len(), 16 << 7);
        assert_eq!(u16::from_le_bytes([frame[4], frame[5]]), 0x0B);
    }

    #[test]
    fn unsupported_and_malformed_frames_are_visible() {
        assert!(matches!(
            Iec61937Framer::new().frame(AudioCodecId::TrueHd, &[0; 16]),
            Err(DylError::NotSupported(_))
        ));
        assert!(matches!(
            Iec61937Framer::new().frame(AudioCodecId::Ac3, &[0; 3]),
            Err(DylError::InvalidArgument(_))
        ));
    }
}
