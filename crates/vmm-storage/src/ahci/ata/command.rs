// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The non-queued ATA task file. A zero sector count encodes the
//! largest transfer of that addressing mode.
use super::super::bits::*;
use vmm_devices::blkdev::ByteRange;

pub(super) const SECTOR: u64 = 512;
pub(super) const MAX_TRANSFER: u64 = SECTOR * 65536;
pub(super) const LBA28: u64 = 1 << 28;
pub(super) const ID_NOT_FOUND: u32 = 0x1041;
pub(super) const IO_ERROR: u32 = 0x4041;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Identify,
    Read(ByteRange),
    Write(ByteRange),
    Verify(ByteRange),
    Flush,
    Cache(bool),
    TransferMode(u8),
    Power,
    Idle,
}

impl Command {
    pub(super) fn decode(
        fis: &[u8; FIS_D2H_LEN],
        sectors: u64,
    ) -> Result<Self, u32> {
        let range = |extended| extent(fis, extended, sectors);
        Ok(match fis[2] {
            ATA_ATA_IDENTIFY => Self::Identify,
            // READ / WRITE SECTORS and DMA, with their EXT forms.
            0x20 | 0xc8 => Self::Read(range(false)?),
            0x24 | 0x25 => Self::Read(range(true)?),
            0x30 | 0xca => Self::Write(range(false)?),
            0x34 | 0x35 => Self::Write(range(true)?),
            ATA_READ_VERIFY => Self::Verify(range(false)?),
            ATA_READ_VERIFY48 => Self::Verify(range(true)?),
            0xe7 | 0xea => Self::Flush,
            ATA_CHECK_POWER_MODE => Self::Power,
            ATA_STANDBY_IMMEDIATE
            | ATA_IDLE_IMMEDIATE
            | ATA_STANDBY_CMD
            | ATA_IDLE_CMD
            | ATA_SLEEP => Self::Idle,
            ATA_SETFEATURES => match fis[3] {
                0x02 => Self::Cache(true),
                0x82 => Self::Cache(false),
                0x03 if matches!(fis[12], 0 | 1 | 8..=12 | 0x20..=0x22 | 0x40..=0x46) => {
                    Self::TransferMode(fis[12])
                }
                _ => return Err(TFD_ABORT),
            },
            _ => return Err(TFD_ABORT),
        })
    }

    pub(super) fn bytes(self) -> u64 {
        match self {
            Self::Identify => SECTOR,
            Self::Read(r) | Self::Write(r) => r.len(),
            _ => 0,
        }
    }
}

fn extent(
    fis: &[u8; FIS_D2H_LEN],
    extended: bool,
    sectors: u64,
) -> Result<ByteRange, u32> {
    if fis[7] & 0x40 == 0 {
        return Err(TFD_ABORT);
    }
    let low = u64::from(u32::from_le_bytes([fis[4], fis[5], fis[6], 0]));
    let (first, count, limit) = if extended {
        let high = u64::from(u32::from_le_bytes([fis[8], fis[9], fis[10], 0]));
        let n = u16::from_le_bytes([fis[12], fis[13]]);
        (
            low | (high << 24),
            u64::from(n.wrapping_sub(1)) + 1,
            sectors,
        )
    } else {
        (
            low | (u64::from(fis[7] & 15) << 24),
            u64::from(fis[12].wrapping_sub(1)) + 1,
            sectors.min(LBA28),
        )
    };
    ByteRange::from_blocks(first, count, SECTOR, limit).ok_or(ID_NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addressing_and_zero_counts() {
        let mut f = [0; 20];
        f[7] = 0x41;
        f[2] = 0xc8;
        f[8] = 0x10;
        f[4] = 3;
        let a = (1 << 24) + 3;
        assert_eq!(
            Command::decode(&f, a + 256),
            Ok(Command::Read(ByteRange::new(a * 512, 256 * 512).unwrap()))
        );
        assert_eq!(Command::decode(&f, a + 255), Err(ID_NOT_FOUND));
        f[2] = 0x35;
        let b = LBA28 + 3;
        assert_eq!(
            Command::decode(&f, b + 65536),
            Ok(Command::Write(
                ByteRange::new(b * 512, MAX_TRANSFER).unwrap()
            ))
        );
        assert_eq!(Command::decode(&f, b + 65535), Err(ID_NOT_FOUND));
        f[2] = 0x60;
        assert_eq!(Command::decode(&f, b), Err(TFD_ABORT));
    }
}
