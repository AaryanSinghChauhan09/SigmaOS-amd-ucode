#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
// SigmaOS-amd-ucode - AMD CPU Microcode Updates component
// amd-ucode-style early microcode loading for AMD processors,
// SigmaOS-native component's amd-ucode package.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

// ============================================================================
// CPU MICROCODE INFO
// ============================================================================

/// AMD CPU family/model info
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuId {
    /// Family ID (e.g. 0x17 = Zen)
    pub family: u8,
    /// Model ID
    pub model: u8,
    /// Stepping
    pub stepping: u8,
}

impl CpuId {
    /// Parse from CPUID leaf 1 EBX/EDX (simplified)
    pub fn from_cpuid(eax: u32) -> Self {
        // Family = bits 8-11 + bits 20-27 (extended)
        // Model = bits 4-7 + bits 16-19 (extended)
        let base_family = ((eax >> 8) & 0xF) as u8;
        let base_model = ((eax >> 4) & 0xF) as u8;
        let ext_family = ((eax >> 20) & 0xFF) as u8;
        let ext_model = ((eax >> 16) & 0xF) as u8;
        let family = if base_family == 0xF {
            base_family + ext_family
        } else {
            base_family
        };
        let model = if base_family == 0xF || base_family == 0x6 {
            (ext_model << 4) | base_model
        } else {
            base_model
        };
        Self {
            family,
            model,
            stepping: (eax & 0xF) as u8,
        }
    }

    /// Human-readable CPU name guess
    pub fn cpu_name(&self) -> &'static str {
        match (self.family, self.model) {
            (0x17, 0x00..=0x0F) => "AMD Zen/Zen+",
            (0x17, 0x30..=0x3F) => "AMD Zen 2",
            (0x17, 0x20..=0x2F) => "AMD Zen 3",
            (0x17, 0x60..=0x6F) => "AMD Zen 3",
            (0x17, 0x70..=0x7F) | (0x17, 0xA0..=0xAF) => "AMD Zen",
            (0x19, 0x00..=0x0F) | (0x19, 0x10..=0x4F) => "AMD Zen 4",
            _ => "AMD CPU",
        }
    }

    /// Whether this CPU needs microcode update
    pub fn needs_ucode(&self) -> bool {
        // All AMD CPUs since family 0x10 (Barcelona) can use microcode updates
        self.family >= 0x10
    }

    /// Internal signature used to match [`MicrocodeUpdate`]s.
    pub fn signature(&self) -> u32 {
        cpu_signature(self)
    }
}

/// Microcode patch level info
#[derive(Debug, Clone)]
pub struct MicrocodeInfo {
    /// Current microcode patch level
    pub patch_level: u32,
    /// Date of microcode (YYYYMMDD format)
    pub date: u32,
    /// CPU signature this microcode applies to
    pub cpu_signature: u32,
    /// Whether this is the latest
    pub is_latest: bool,
}

/// A microcode update file
#[derive(Debug, Clone)]
pub struct MicrocodeUpdate {
    /// CPU signature this applies to
    pub cpu_signature: u32,
    /// Patch level
    pub patch_level: u32,
    /// Date (YYYYMMDD)
    pub date: u32,
    /// Binary microcode data
    pub data: Vec<u8>,
    /// Whether this is a late-load update (vs early-load)
    pub late_load: bool,
}

impl MicrocodeUpdate {
    /// Whether this update applies to a given CPU
    pub fn applies_to(&self, cpu: &CpuId) -> bool {
        self.cpu_signature == cpu_signature(cpu)
    }

    /// Whether this update is newer than current
    pub fn is_newer(&self, current: &MicrocodeInfo) -> bool {
        self.patch_level > current.patch_level
            || (self.patch_level == current.patch_level && self.date > current.date)
    }
}

// ============================================================================
// MICROCODE MANAGER
// ============================================================================

/// Microcode update manager
pub struct UcodeManager {
    /// Available updates
    updates: Mutex<Vec<MicrocodeUpdate>>,
    /// Current microcode per CPU (signature -> info)
    current: Mutex<HashMap<u32, MicrocodeInfo>>,
    /// Whether early loading is enabled (initramfs)
    early_load: Mutex<bool>,
    /// Whether late loading is enabled (runtime)
    late_load: Mutex<bool>,
}

impl UcodeManager {
    pub fn new() -> Self {
        Self {
            updates: Mutex::new(Vec::new()),
            current: Mutex::new(HashMap::new()),
            early_load: Mutex::new(true), // recommended
            late_load: Mutex::new(true),  // fallback
        }
    }

    /// Add a microcode update
    pub fn add_update(&self, update: MicrocodeUpdate) {
        self.updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(update);
    }

    /// Parse an AMD microcode container image and register every patch it
    /// contains. Returns the number of (patch, CPU) updates added.
    pub fn load_container(&self, data: &[u8]) -> Result<usize, UcodeError> {
        let parsed = parse_container(data)?;
        let n = parsed.len();
        for u in parsed {
            self.add_update(u);
        }
        Ok(n)
    }

    /// Load a container from the filesystem (e.g. `/lib/firmware/amd-ucode/*.bin`).
    pub fn load_container_file(&self, path: &std::path::Path) -> Result<usize, UcodeError> {
        let data = std::fs::read(path)
            .map_err(|e| UcodeError::LoadFailed(format!("{}: {e}", path.display())))?;
        self.load_container(&data)
    }

    /// Get current microcode for a CPU signature
    pub fn current_ucode(&self, signature: u32) -> Option<MicrocodeInfo> {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&signature)
            .cloned()
    }

    /// Set current microcode level
    pub fn set_current(&self, signature: u32, patch_level: u32, date: u32) {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                signature,
                MicrocodeInfo {
                    patch_level,
                    date,
                    cpu_signature: signature,
                    is_latest: false,
                },
            );
    }

    /// Find best update for a CPU
    pub fn best_update(&self, cpu: &CpuId) -> Option<MicrocodeUpdate> {
        let signature = cpu_signature(cpu);
        let current = self.current_ucode(signature);
        let updates = self.updates.lock().unwrap_or_else(|e| e.into_inner());
        updates
            .iter()
            .filter(|u| u.applies_to(cpu))
            .filter(|u| current.as_ref().map(|c| u.is_newer(c)).unwrap_or(true))
            .max_by_key(|u| (u.patch_level, u.date))
            .cloned()
    }

    /// Check if CPU needs update
    pub fn needs_update(&self, cpu: &CpuId) -> bool {
        self.best_update(cpu).is_some()
    }

    /// Get all updates for a CPU
    pub fn updates_for_cpu(&self, cpu: &CpuId) -> Vec<MicrocodeUpdate> {
        self.updates
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.applies_to(cpu))
            .cloned()
            .collect()
    }

    /// Enable/disable early loading
    pub fn set_early_load(&self, enabled: bool) {
        *self.early_load.lock().unwrap_or_else(|e| e.into_inner()) = enabled;
    }

    pub fn early_load_enabled(&self) -> bool {
        *self.early_load.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Enable/disable late loading
    pub fn set_late_load(&self, enabled: bool) {
        *self.late_load.lock().unwrap_or_else(|e| e.into_inner()) = enabled;
    }

    pub fn late_load_enabled(&self) -> bool {
        *self.late_load.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Generate initramfs microcode inclusion recommendation
    pub fn initramfs_recommendation(&self) -> &'static str {
        if self.early_load_enabled() {
            "Include amd-ucode in initramfs before other hooks"
        } else {
            "Early loading disabled; late loading will apply at runtime"
        }
    }

    /// List all available updates
    pub fn list_updates(&self) -> Vec<MicrocodeUpdate> {
        self.updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Count updates
    pub fn update_count(&self) -> usize {
        self.updates.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Default for UcodeManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute CPU signature from family/model/stepping
fn cpu_signature(cpu: &CpuId) -> u32 {
    // Simplified signature: family(8) | model(4) | stepping(4) in high bits
    ((cpu.family as u32) << 24) | ((cpu.model as u32) << 16) | ((cpu.stepping as u32) << 8)
}

// ============================================================================
// AMD MICROCODE CONTAINER FORMAT
// ============================================================================
//
// Layout (see linux-firmware amd-ucode/ and arch/x86/kernel/cpu/microcode/amd.c):
//   u32 magic = 0x00414d44 ("DMA\0")
//   u32 equiv_table_type = 0
//   u32 equiv_table_len   (bytes; entries are 16 bytes each, list ends with
//                          a zeroed terminator entry)
//   equiv_table_len bytes of equivalence entries:
//     u32 installed_cpu      (CPUID.1.EAX format)
//     u32 fixed_errata_mask
//     u32 fixed_errata_compare
//     u16 equiv_cpu          (equivalence class id; 0 = terminator)
//     u16 reserved
//   then patch sections until EOF or a new "DMA\0" container:
//     u32 section_type = 1
//     u32 patch_length  (bytes of patch data following this 8-byte header,
//                        i.e. microcode_header_amd + patch payload)
//     microcode_header_amd (64 bytes):
//       u32 data_code, u32 patch_id, u16 patch_data_id, u8 patch_data_len,
//       u8 init_flag, u32 checksum, u32 nb_dev_id, u32 sb_dev_id,
//       u16 equiv_cpu_id, u8 nb_rev_id, u8 sb_rev_id, u8 bios_api_rev,
//       u8 reserved[3], u32 match_reg[8]
//     ... patch payload (match_reg-sized blocks, length in patch_data_len)

const CONTAINER_MAGIC: u32 = 0x0041_4d44;
const EQ_TABLE_TYPE: u32 = 0;
const PATCH_SECTION_TYPE: u32 = 1;
const EQ_ENTRY_SIZE: usize = 16;
const CONTAINER_HEADER_SIZE: usize = 12;
const PATCH_SECTION_HEADER_SIZE: usize = 8;
const UCODE_HEADER_SIZE: usize = 64;
/// Offset of `equiv_cpu_id` (u16) inside `microcode_header_amd`.
const EQUIV_ID_OFFSET: usize = 24;
/// Offset of `patch_id` (u32) inside `microcode_header_amd`.
const PATCH_ID_OFFSET: usize = 4;

fn read_u16(buf: &[u8], off: usize) -> Option<u16> {
    buf.get(off..off + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Parse an AMD microcode container image (`microcode_amd*.bin`) into a list
/// of [`MicrocodeUpdate`]s, one per (patch, equivalent-CPU) pair.
///
/// Signatures are translated into the crate's [`cpu_signature`] space via
/// [`CpuId::from_cpuid`], so the resulting updates work with
/// [`MicrocodeUpdate::applies_to`] and [`UcodeManager::updates_for_cpu`].
pub fn parse_container(data: &[u8]) -> Result<Vec<MicrocodeUpdate>, UcodeError> {
    let bad = |m: &str| UcodeError::ContainerParse(m.to_string());
    if data.len() < CONTAINER_HEADER_SIZE {
        return Err(bad("truncated container header"));
    }
    if read_u32(data, 0) != Some(CONTAINER_MAGIC) {
        return Err(bad("missing DMA\\0 magic"));
    }
    if read_u32(data, 4) != Some(EQ_TABLE_TYPE) {
        return Err(bad("invalid equivalence table type"));
    }
    let eq_len = read_u32(data, 8).ok_or_else(|| bad("truncated header"))? as usize;
    let eq_end = CONTAINER_HEADER_SIZE
        .checked_add(eq_len)
        .filter(|e| *e <= data.len())
        .ok_or_else(|| bad("equivalence table out of bounds"))?;

    // equiv_id -> cpu signatures it applies to
    let mut equiv_map: HashMap<u16, Vec<u32>> = HashMap::new();
    let mut off = CONTAINER_HEADER_SIZE;
    while off + EQ_ENTRY_SIZE <= eq_end {
        let installed_cpu = read_u32(data, off).unwrap_or(0);
        let equiv_id = read_u16(data, off + 12).unwrap_or(0);
        if equiv_id != 0 {
            let cpu = CpuId::from_cpuid(installed_cpu);
            let sig = cpu_signature(&cpu);
            let list = equiv_map.entry(equiv_id).or_default();
            if !list.contains(&sig) {
                list.push(sig);
            }
        }
        off += EQ_ENTRY_SIZE;
    }

    let mut updates = Vec::new();
    let mut cursor = eq_end;
    while cursor + PATCH_SECTION_HEADER_SIZE <= data.len() {
        let section_type = read_u32(data, cursor).unwrap_or(0);
        if section_type == CONTAINER_MAGIC {
            break; // concatenated container
        }
        if section_type != PATCH_SECTION_TYPE {
            return Err(bad(&format!(
                "invalid patch section type {section_type:#x}"
            )));
        }
        let patch_len =
            read_u32(data, cursor + 4).ok_or_else(|| bad("truncated section header"))? as usize;
        let patch_start = cursor + PATCH_SECTION_HEADER_SIZE;
        let patch_end = patch_start
            .checked_add(patch_len)
            .filter(|e| *e <= data.len())
            .ok_or_else(|| bad("patch section out of bounds"))?;
        if patch_len < UCODE_HEADER_SIZE {
            return Err(bad("patch smaller than microcode header"));
        }
        let equiv_id = read_u16(data, patch_start + EQUIV_ID_OFFSET).unwrap_or(0);
        let patch_level = read_u32(data, patch_start + PATCH_ID_OFFSET).unwrap_or(0);
        let Some(sigs) = equiv_map.get(&equiv_id) else {
            // Patch targets an equivalence class absent from the table;
            // real kernels warn and skip it.
            cursor = patch_end;
            continue;
        };
        for &sig in sigs {
            updates.push(MicrocodeUpdate {
                cpu_signature: sig,
                patch_level,
                date: 0,
                data: data[patch_start..patch_end].to_vec(),
                late_load: false,
            });
        }
        cursor = patch_end;
    }
    Ok(updates)
}

#[derive(Debug)]
pub enum UcodeError {
    NoUpdateForCpu,
    AlreadyLatest,
    LoadFailed(String),
    NotAmdCpu,
    ContainerParse(String),
}

impl fmt::Display for UcodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoUpdateForCpu => write!(f, "no microcode update for this CPU"),
            Self::AlreadyLatest => write!(f, "microcode already up to date"),
            Self::LoadFailed(m) => write!(f, "load failed: {}", m),
            Self::NotAmdCpu => write!(f, "not an AMD CPU"),
            Self::ContainerParse(m) => write!(f, "container parse error: {m}"),
        }
    }
}
impl std::error::Error for UcodeError {}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn zen3_cpu() -> CpuId {
        CpuId {
            family: 0x17,
            model: 0x21,
            stepping: 0x2,
        } // Zen 3 (Vermeer)
    }

    fn zen4_cpu() -> CpuId {
        CpuId {
            family: 0x19,
            model: 0x11,
            stepping: 0x0,
        } // Zen 4
    }

    fn make_update(signature: u32, patch: u32, date: u32) -> MicrocodeUpdate {
        MicrocodeUpdate {
            cpu_signature: signature,
            patch_level: patch,
            date,
            data: vec![0xAB; 64],
            late_load: false,
        }
    }

    #[test]
    fn test_cpu_signature() {
        let cpu = zen3_cpu();
        let sig = cpu_signature(&cpu);
        assert!(sig > 0);
        // Same CPU should give same signature
        assert_eq!(sig, cpu_signature(&zen3_cpu()));
    }

    #[test]
    fn test_cpu_needs_ucode() {
        assert!(zen3_cpu().needs_ucode());
        assert!(zen4_cpu().needs_ucode());
        // Very old CPU (family < 0x10) doesn't need it
        let old = CpuId {
            family: 0x05,
            model: 0x04,
            stepping: 0x0,
        };
        assert!(!old.needs_ucode());
    }

    #[test]
    fn test_cpu_name() {
        assert!(zen3_cpu().cpu_name().contains("Zen"));
        assert!(zen4_cpu().cpu_name().contains("Zen"));
    }

    #[test]
    fn test_best_update() {
        let mgr = UcodeManager::new();
        let cpu = zen3_cpu();
        let sig = cpu_signature(&cpu);

        // Add older update
        mgr.add_update(make_update(sig, 0x01000000, 20200101));
        // Add newer update
        mgr.add_update(make_update(sig, 0x01000001, 20210101));
        // Add for different CPU
        mgr.add_update(make_update(
            cpu_signature(&zen4_cpu()),
            0x02000000,
            20220101,
        ));

        let best = mgr.best_update(&cpu).unwrap();
        assert_eq!(best.patch_level, 0x01000001); // newest for this CPU
        assert_eq!(best.date, 20210101);
    }

    #[test]
    fn test_needs_update() {
        let mgr = UcodeManager::new();
        let cpu = zen3_cpu();
        let sig = cpu_signature(&cpu);
        mgr.add_update(make_update(sig, 0x01000001, 20210101));
        assert!(mgr.needs_update(&cpu)); // no current → needs update

        // Set current to latest
        mgr.set_current(sig, 0x01000001, 20210101);
        assert!(!mgr.needs_update(&cpu)); // already latest
    }

    #[test]
    fn test_early_late_load() {
        let mgr = UcodeManager::new();
        assert!(mgr.early_load_enabled());
        assert!(mgr.late_load_enabled());
        mgr.set_early_load(false);
        assert!(!mgr.early_load_enabled());
        assert!(mgr.initramfs_recommendation().contains("disabled"));
    }

    #[test]
    fn test_updates_for_cpu() {
        let mgr = UcodeManager::new();
        let cpu = zen3_cpu();
        let sig = cpu_signature(&cpu);
        mgr.add_update(make_update(sig, 1, 20200101));
        mgr.add_update(make_update(sig, 2, 20210101));
        mgr.add_update(make_update(cpu_signature(&zen4_cpu()), 3, 20220101));

        let updates = mgr.updates_for_cpu(&cpu);
        assert_eq!(updates.len(), 2);
        assert!(updates.iter().all(|u| u.applies_to(&cpu)));
    }

    /// Build a synthetic container: one equiv entry + one patch section.
    fn make_container() -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&CONTAINER_MAGIC.to_le_bytes());
        d.extend_from_slice(&EQ_TABLE_TYPE.to_le_bytes());
        d.extend_from_slice(&32u32.to_le_bytes()); // two 16-byte entries
                                                   // installed_cpu: CPUID.1.EAX encoding fam=0x17 model=0x21 step=0x2
        let eax: u32 = (8 << 20) | (2 << 16) | (0xF << 8) | (1 << 4) | 2;
        d.extend_from_slice(&eax.to_le_bytes());
        d.extend_from_slice(&[0u8; 8]); // errata mask/compare
        d.extend_from_slice(&0x8710u16.to_le_bytes()); // equiv_id
        d.extend_from_slice(&0u16.to_le_bytes()); // reserved
        d.extend_from_slice(&[0u8; 16]); // terminator entry
                                         // patch section
        let patch_len = UCODE_HEADER_SIZE + 16;
        d.extend_from_slice(&PATCH_SECTION_TYPE.to_le_bytes());
        d.extend_from_slice(&(patch_len as u32).to_le_bytes());
        let mut hdr = vec![0u8; UCODE_HEADER_SIZE];
        hdr[4..8].copy_from_slice(&0x1122_3344u32.to_le_bytes()); // patch_id
        hdr[EQUIV_ID_OFFSET..EQUIV_ID_OFFSET + 2].copy_from_slice(&0x8710u16.to_le_bytes());
        d.extend_from_slice(&hdr);
        d.extend_from_slice(&[0xAA; 16]); // payload
        d
    }

    #[test]
    fn test_parse_container() {
        let updates = parse_container(&make_container()).unwrap();
        assert_eq!(updates.len(), 1);
        let u = &updates[0];
        assert_eq!(u.patch_level, 0x1122_3344);
        assert_eq!(u.data.len(), UCODE_HEADER_SIZE + 16);
        let cpu = CpuId {
            family: 0x17,
            model: 0x21,
            stepping: 0x2,
        };
        assert!(u.applies_to(&cpu));
        assert!(!u.applies_to(&zen4_cpu()));
    }

    #[test]
    fn test_parse_container_rejects_bad_magic() {
        let mut d = make_container();
        d[0] = b'X';
        assert!(matches!(
            parse_container(&d),
            Err(UcodeError::ContainerParse(_))
        ));
        assert!(parse_container(&[]).is_err());
    }

    #[test]
    fn test_load_container_into_manager() {
        let mgr = UcodeManager::new();
        let n = mgr.load_container(&make_container()).unwrap();
        assert_eq!(n, 1);
        let cpu = CpuId {
            family: 0x17,
            model: 0x21,
            stepping: 0x2,
        };
        assert!(mgr.best_update(&cpu).is_some());
    }

    #[test]
    fn test_update_is_newer() {
        let current = MicrocodeInfo {
            patch_level: 100,
            date: 20200101,
            cpu_signature: 0,
            is_latest: false,
        };
        let newer = MicrocodeUpdate {
            cpu_signature: 0,
            patch_level: 101,
            date: 20200101,
            data: vec![],
            late_load: false,
        };
        assert!(newer.is_newer(&current));

        let same = MicrocodeUpdate {
            cpu_signature: 0,
            patch_level: 100,
            date: 20200101,
            data: vec![],
            late_load: false,
        };
        assert!(!same.is_newer(&current));
    }
}
