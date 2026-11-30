//! Minimal MBR / GPT parsing of an image's first sectors (for `etcher info`).

const SECTOR: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableKind {
    Mbr,
    Gpt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    pub index: u32,
    /// MBR type byte as hex (e.g. "0x83") or GPT type GUID.
    pub type_id: String,
    pub name: Option<String>,
    pub offset: u64,
    pub size: u64,
    pub bootable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionTable {
    pub kind: TableKind,
    pub partitions: Vec<Partition>,
}

/// Parse the partition table from the start of a (decompressed) image.
/// Returns `None` if there's no valid MBR signature.
pub fn parse(head: &[u8]) -> Option<PartitionTable> {
    if head.len() < SECTOR || head[510] != 0x55 || head[511] != 0xAA {
        return None;
    }
    let mbr = parse_mbr(head);
    let protective = mbr.len() == 1 && mbr[0].type_id == "0xee";
    if protective && let Some(gpt) = parse_gpt(head) {
        return Some(gpt);
    }
    Some(PartitionTable {
        kind: TableKind::Mbr,
        partitions: mbr,
    })
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn le64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn parse_mbr(head: &[u8]) -> Vec<Partition> {
    (0..4)
        .filter_map(|i| {
            let e = &head[446 + i * 16..446 + (i + 1) * 16];
            let ptype = e[4];
            let start = le32(e, 8) as u64;
            let count = le32(e, 12) as u64;
            (ptype != 0 && count != 0).then(|| Partition {
                index: i as u32 + 1,
                type_id: format!("0x{ptype:02x}"),
                name: None,
                offset: start * SECTOR as u64,
                size: count * SECTOR as u64,
                bootable: e[0] == 0x80,
            })
        })
        .collect()
}

fn parse_gpt(head: &[u8]) -> Option<PartitionTable> {
    let hdr = head.get(SECTOR..2 * SECTOR)?;
    if &hdr[0..8] != b"EFI PART" {
        return None;
    }
    let entries_lba = le64(hdr, 72) as usize;
    let count = le32(hdr, 80) as usize;
    let entry_size = le32(hdr, 84) as usize;
    if entry_size < 128 || count > 1024 {
        return None;
    }
    let mut partitions = Vec::new();
    for i in 0..count {
        let off = entries_lba.checked_mul(SECTOR)? + i * entry_size;
        let Some(e) = head.get(off..off + 128) else {
            break;
        };
        if e[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = le64(e, 32);
        let last = le64(e, 40);
        let name_utf16: Vec<u16> = e[56..128]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        let name = String::from_utf16_lossy(&name_utf16);
        partitions.push(Partition {
            index: i as u32 + 1,
            type_id: format_guid(&e[0..16]),
            name: (!name.is_empty()).then_some(name),
            offset: first * SECTOR as u64,
            size: (last.saturating_sub(first) + 1) * SECTOR as u64,
            bootable: le64(e, 48) & (1 << 2) != 0, // legacy BIOS bootable
        });
    }
    Some(PartitionTable {
        kind: TableKind::Gpt,
        partitions,
    })
}

/// GPT GUIDs store the first three fields little-endian.
fn format_guid(b: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        le32(b, 0),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mbr_image() -> Vec<u8> {
        let mut img = vec![0u8; 4096];
        // Partition 1: FAT32 LBA, bootable, start 8192, 524288 sectors
        img[446] = 0x80;
        img[446 + 4] = 0x0c;
        img[446 + 8..446 + 12].copy_from_slice(&8192u32.to_le_bytes());
        img[446 + 12..446 + 16].copy_from_slice(&524288u32.to_le_bytes());
        // Partition 2: Linux
        img[462 + 4] = 0x83;
        img[462 + 8..462 + 12].copy_from_slice(&532480u32.to_le_bytes());
        img[462 + 12..462 + 16].copy_from_slice(&1000u32.to_le_bytes());
        img[510] = 0x55;
        img[511] = 0xAA;
        img
    }

    #[test]
    fn parses_mbr() {
        let t = parse(&mbr_image()).unwrap();
        assert_eq!(t.kind, TableKind::Mbr);
        assert_eq!(t.partitions.len(), 2);
        assert_eq!(t.partitions[0].type_id, "0x0c");
        assert!(t.partitions[0].bootable);
        assert_eq!(t.partitions[0].offset, 8192 * 512);
        assert_eq!(t.partitions[1].size, 1000 * 512);
    }

    #[test]
    fn parses_gpt() {
        let mut img = vec![0u8; 34 * 512];
        img[446 + 4] = 0xee;
        img[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        img[510] = 0x55;
        img[511] = 0xAA;
        let h = 512;
        img[h..h + 8].copy_from_slice(b"EFI PART");
        img[h + 72..h + 80].copy_from_slice(&2u64.to_le_bytes());
        img[h + 80..h + 84].copy_from_slice(&128u32.to_le_bytes());
        img[h + 84..h + 88].copy_from_slice(&128u32.to_le_bytes());
        let e = 1024;
        // EFI System Partition GUID C12A7328-F81F-11D2-BA4B-00A0C93EC93B
        img[e..e + 16].copy_from_slice(&[
            0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
            0xc9, 0x3b,
        ]);
        img[e + 16] = 1; // unique GUID non-zero
        img[e + 32..e + 40].copy_from_slice(&2048u64.to_le_bytes());
        img[e + 40..e + 48].copy_from_slice(&4095u64.to_le_bytes());
        for (i, c) in "EFI".encode_utf16().enumerate() {
            img[e + 56 + i * 2..e + 58 + i * 2].copy_from_slice(&c.to_le_bytes());
        }
        let t = parse(&img).unwrap();
        assert_eq!(t.kind, TableKind::Gpt);
        assert_eq!(t.partitions.len(), 1);
        assert_eq!(
            t.partitions[0].type_id,
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
        );
        assert_eq!(t.partitions[0].name.as_deref(), Some("EFI"));
        assert_eq!(t.partitions[0].size, 2048 * 512);
    }

    #[test]
    fn rejects_no_signature() {
        assert!(parse(&[0u8; 1024]).is_none());
    }
}
