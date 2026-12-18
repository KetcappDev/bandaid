//! Translation certificates (`VICCERT1`): the containers whose translation a new build
//! produces byte for byte as an older build did, so a record kept under the older build's key
//! may be served under the new one after its payload is checked against the certified hash.

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::path::Path;

pub const MAGIC: &[u8; 8] = b"VICCERT1";
pub const HEADER_LEN: usize = 8 + 32 + 32 + 32 + 4;
pub const ENTRY_LEN: usize = 32 + 1 + 1 + 32 + 32 + 32;
pub const MAX_ENTRIES: u32 = 1 << 20;
/// Flag bits an entry may carry: the translation's program flags and [`FLAG_QUAD_MASK`].
pub const KNOWN_FLAGS: u8 = 0b1000_0011;
/// The entry is the quad mask variant's translation, not the program's own.
pub const FLAG_QUAD_MASK: u8 = 0b1000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CertEntry {
    pub container_blake3: [u8; 32],
    pub wave32: u8,
    pub flags: u8,
    pub rules_old: [u8; 32],
    pub rules_new: [u8; 32],
    pub translated_blake3: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cert {
    pub old_build: [u8; 32],
    pub new_build: [u8; 32],
    pub host_profile_digest: [u8; 32],
    pub entries: Vec<CertEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertError {
    TooShort(usize),
    BadMagic,
    TooManyEntries(u32),
    Length { expected: usize, actual: usize },
    BadWave32 { entry: usize, value: u8 },
    UnknownFlags { entry: usize, value: u8 },
    Duplicate { entry: usize },
    SameBuild,
    Io(String),
}

impl fmt::Display for CertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort(len) => write!(f, "{len} bytes is shorter than a VICCERT1 header"),
            Self::BadMagic => write!(f, "not a VICCERT1 certificate"),
            Self::TooManyEntries(n) => write!(f, "{n} entries is more than {MAX_ENTRIES}"),
            Self::Length { expected, actual } => {
                write!(f, "expected {expected} bytes, found {actual}")
            }
            Self::BadWave32 { entry, value } => {
                write!(f, "entry {entry}: wave32 byte {value} is not 0 or 1")
            }
            Self::UnknownFlags { entry, value } => {
                write!(f, "entry {entry}: unknown flag bits {value:#04x}")
            }
            Self::Duplicate { entry } => {
                write!(f, "entry {entry}: a second entry for the same lookup")
            }
            Self::SameBuild => write!(f, "old and new build are the same"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CertError {}

/// What a translation is looked up by under the new build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CertLookup {
    pub container_blake3: [u8; 32],
    pub wave32: u8,
    pub flags: u8,
    pub rules_new: [u8; 32],
}

impl CertEntry {
    pub fn lookup(&self) -> CertLookup {
        CertLookup {
            container_blake3: self.container_blake3,
            wave32: self.wave32,
            flags: self.flags,
            rules_new: self.rules_new,
        }
    }

    /// Whether `payload` is the translation this entry certifies.
    pub fn certifies(&self, payload: &[u8]) -> bool {
        *blake3::hash(payload).as_bytes() == self.translated_blake3
    }
}

fn take<const N: usize>(bytes: &[u8], at: &mut usize) -> [u8; N] {
    let out = bytes[*at..*at + N]
        .try_into()
        .expect("bounds checked by the caller");
    *at += N;
    out
}

impl Cert {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.entries.len() * ENTRY_LEN);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.old_build);
        out.extend_from_slice(&self.new_build);
        out.extend_from_slice(&self.host_profile_digest);
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.container_blake3);
            out.push(e.wave32);
            out.push(e.flags);
            out.extend_from_slice(&e.rules_old);
            out.extend_from_slice(&e.rules_new);
            out.extend_from_slice(&e.translated_blake3);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CertError> {
        if bytes.len() < HEADER_LEN {
            return Err(CertError::TooShort(bytes.len()));
        }
        if &bytes[..8] != MAGIC {
            return Err(CertError::BadMagic);
        }
        let mut at = 8;
        let old_build = take::<32>(bytes, &mut at);
        let new_build = take::<32>(bytes, &mut at);
        let host_profile_digest = take::<32>(bytes, &mut at);
        let count = u32::from_le_bytes(take::<4>(bytes, &mut at));
        if count > MAX_ENTRIES {
            return Err(CertError::TooManyEntries(count));
        }
        let expected = HEADER_LEN + count as usize * ENTRY_LEN;
        if bytes.len() != expected {
            return Err(CertError::Length {
                expected,
                actual: bytes.len(),
            });
        }
        if old_build == new_build {
            return Err(CertError::SameBuild);
        }
        let mut entries = Vec::with_capacity(count as usize);
        let mut seen = std::collections::HashSet::with_capacity(count as usize);
        for entry in 0..count as usize {
            let e = CertEntry {
                container_blake3: take::<32>(bytes, &mut at),
                wave32: take::<1>(bytes, &mut at)[0],
                flags: take::<1>(bytes, &mut at)[0],
                rules_old: take::<32>(bytes, &mut at),
                rules_new: take::<32>(bytes, &mut at),
                translated_blake3: take::<32>(bytes, &mut at),
            };
            if e.wave32 > 1 {
                return Err(CertError::BadWave32 {
                    entry,
                    value: e.wave32,
                });
            }
            if e.flags & !KNOWN_FLAGS != 0 {
                return Err(CertError::UnknownFlags {
                    entry,
                    value: e.flags,
                });
            }
            if !seen.insert(e.lookup()) {
                return Err(CertError::Duplicate { entry });
            }
            entries.push(e);
        }
        Ok(Self {
            old_build,
            new_build,
            host_profile_digest,
            entries,
        })
    }

    /// Reads and decodes the certificate at `path`, refusing a file longer than the largest
    /// certificate before reading it.
    pub fn read(path: &Path) -> Result<Self, CertError> {
        let max = HEADER_LEN + MAX_ENTRIES as usize * ENTRY_LEN;
        let file = std::fs::File::open(path).map_err(|e| CertError::Io(e.to_string()))?;
        let len = file
            .metadata()
            .map_err(|e| CertError::Io(e.to_string()))?
            .len();
        if len > max as u64 {
            return Err(CertError::Length {
                expected: max,
                actual: len.min(usize::MAX as u64) as usize,
            });
        }
        let mut bytes = Vec::with_capacity(len as usize);
        file.take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| CertError::Io(e.to_string()))?;
        Self::decode(&bytes)
    }

    /// The certificate's entries for this build and host, or `None` when it was made for
    /// another build or another host profile.
    pub fn arm(self, current_build: &[u8; 32], host_profile_digest: &[u8; 32]) -> Option<Armed> {
        if self.new_build != *current_build || self.host_profile_digest != *host_profile_digest {
            return None;
        }
        let index = self.entries.iter().map(|e| (e.lookup(), *e)).collect();
        Some(Armed {
            old_build: self.old_build,
            new_build: self.new_build,
            index,
        })
    }
}

/// A certificate accepted for the running build and host.
#[derive(Debug)]
pub struct Armed {
    pub old_build: [u8; 32],
    pub new_build: [u8; 32],
    index: HashMap<CertLookup, CertEntry>,
}

impl Armed {
    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn find(&self, lookup: &CertLookup) -> Option<&CertEntry> {
        self.index.get(lookup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(n: u8) -> CertEntry {
        CertEntry {
            container_blake3: [n; 32],
            wave32: n & 1,
            flags: if n % 3 == 0 { FLAG_QUAD_MASK | 1 } else { 2 },
            rules_old: [n.wrapping_add(1); 32],
            rules_new: [n.wrapping_add(2); 32],
            translated_blake3: *blake3::hash(&[n]).as_bytes(),
        }
    }

    fn cert(n: u8) -> Cert {
        Cert {
            old_build: [0xa0; 32],
            new_build: [0xb0; 32],
            host_profile_digest: [0xc0; 32],
            entries: (0..n).map(entry).collect(),
        }
    }

    #[test]
    fn round_trips_byte_for_byte() {
        for n in [0, 1, 7] {
            let c = cert(n);
            let bytes = c.encode();
            assert_eq!(bytes.len(), HEADER_LEN + n as usize * ENTRY_LEN);
            assert_eq!(&bytes[..8], MAGIC);
            assert_eq!(Cert::decode(&bytes).unwrap(), c);
            assert_eq!(Cert::decode(&bytes).unwrap().encode(), bytes);
        }
    }

    #[test]
    fn refuses_hostile_input() {
        let good = cert(3).encode();
        for cut in [0, 7, HEADER_LEN - 1] {
            assert_eq!(Cert::decode(&good[..cut]), Err(CertError::TooShort(cut)));
        }
        for cut in [HEADER_LEN, good.len() - 1] {
            assert!(matches!(
                Cert::decode(&good[..cut]),
                Err(CertError::Length { .. })
            ));
        }
        let mut longer = good.clone();
        longer.push(0);
        assert!(matches!(
            Cert::decode(&longer),
            Err(CertError::Length { .. })
        ));
        let mut magic = good.clone();
        magic[7] = b'2';
        assert_eq!(Cert::decode(&magic), Err(CertError::BadMagic));
        let mut huge = good.clone();
        huge[HEADER_LEN - 4..HEADER_LEN].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            Cert::decode(&huge),
            Err(CertError::TooManyEntries(u32::MAX))
        );
        let mut lying = good.clone();
        lying[HEADER_LEN - 4..HEADER_LEN].copy_from_slice(&4u32.to_le_bytes());
        assert!(matches!(
            Cert::decode(&lying),
            Err(CertError::Length { .. })
        ));
        let mut wave = good.clone();
        wave[HEADER_LEN + 32] = 2;
        assert_eq!(
            Cert::decode(&wave),
            Err(CertError::BadWave32 { entry: 0, value: 2 })
        );
        let mut flags = good.clone();
        flags[HEADER_LEN + ENTRY_LEN + 33] = 0b0100_0000;
        assert_eq!(
            Cert::decode(&flags),
            Err(CertError::UnknownFlags {
                entry: 1,
                value: 0b0100_0000
            })
        );
        let mut dup = cert(2);
        dup.entries[1] = dup.entries[0];
        dup.entries[1].translated_blake3 = [9; 32];
        assert_eq!(
            Cert::decode(&dup.encode()),
            Err(CertError::Duplicate { entry: 1 })
        );
        let mut same = cert(1);
        same.new_build = same.old_build;
        assert_eq!(Cert::decode(&same.encode()), Err(CertError::SameBuild));
        for n in 0..=255u8 {
            let mut fuzz = good.clone();
            let at = (n as usize * 37) % fuzz.len();
            fuzz[at] ^= n.max(1);
            let _ = Cert::decode(&fuzz);
        }
    }

    #[test]
    fn arms_only_for_its_build_and_host_and_finds_by_lookup() {
        let c = cert(4);
        assert!(c.clone().arm(&[0xa0; 32], &[0xc0; 32]).is_none());
        assert!(c.clone().arm(&[0xb0; 32], &[0xc1; 32]).is_none());
        let armed = c.clone().arm(&[0xb0; 32], &[0xc0; 32]).unwrap();
        assert_eq!(armed.len(), 4);
        assert_eq!(armed.old_build, [0xa0; 32]);
        for e in &c.entries {
            assert_eq!(armed.find(&e.lookup()), Some(e));
            let mut other = e.lookup();
            other.rules_new[0] ^= 1;
            assert_eq!(armed.find(&other), None);
        }
        assert!(c.entries[1].certifies(&[1]));
        assert!(!c.entries[1].certifies(&[2]));
    }

    #[test]
    fn reads_from_disk_and_refuses_an_oversized_file() {
        let dir = std::env::temp_dir().join(format!("larp-cert-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("translations.viccert");
        std::fs::write(&path, cert(2).encode()).unwrap();
        assert_eq!(Cert::read(&path).unwrap(), cert(2));
        assert!(matches!(
            Cert::read(&dir.join("missing.viccert")),
            Err(CertError::Io(_))
        ));
        let big = std::fs::File::create(dir.join("big.viccert")).unwrap();
        big.set_len((HEADER_LEN + MAX_ENTRIES as usize * ENTRY_LEN + 1) as u64)
            .unwrap();
        assert!(matches!(
            Cert::read(&dir.join("big.viccert")),
            Err(CertError::Length { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
