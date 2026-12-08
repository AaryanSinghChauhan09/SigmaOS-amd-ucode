#![forbid(unsafe_code)]
//! amd-ucode — AMD CPU microcode container tool.
//!
//! Commands:
//!   load <file>...                       Parse container file(s)
//!   list                                 List registered updates (loads firmware dir)
//!   check <family> <model> <stepping>    Check updates for a CPU (hex ok)
//!   current <family> <model> <stepping> <patch> <date>
//!                                        Record the CPU's current patch level
//!   recommend                            Early/late-load recommendation
//!
//! Firmware dir defaults to /lib/firmware/amd-ucode (override with
//! --firmware-dir DIR or SIGMAOS_AMD_UCODE_DIR).

use amd_ucode::{CpuId, UcodeManager};
use std::path::PathBuf;
use std::process::ExitCode;

const DEFAULT_FW_DIR: &str = "/lib/firmware/amd-ucode";

fn usage() -> ! {
    eprintln!("usage: amd-ucode <load|list|check|current|recommend> [args] [--firmware-dir DIR]");
    std::process::exit(2);
}

/// Arguments with `--firmware-dir <dir>` pairs removed.
fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a == "--firmware-dir" {
            skip = true;
            continue;
        }
        if a.starts_with("--") {
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn parse_num(s: &str) -> Option<u32> {
    s.strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .map_or_else(|| s.parse().ok(), |h| u32::from_str_radix(h, 16).ok())
}

fn fw_dir(args: &[String]) -> PathBuf {
    args.windows(2)
        .find(|w| w[0] == "--firmware-dir")
        .map(|w| PathBuf::from(&w[1]))
        .or_else(|| std::env::var_os("SIGMAOS_AMD_UCODE_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_FW_DIR))
}

fn container_files(dir: &PathBuf) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "bin"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn manager_with_firmware(dir: &PathBuf) -> UcodeManager {
    let mgr = UcodeManager::new();
    for f in container_files(dir) {
        match mgr.load_container_file(&f) {
            Ok(n) => eprintln!("loaded {}: {} updates", f.display(), n),
            Err(e) => eprintln!("warning: {}: {e}", f.display()),
        }
    }
    mgr
}

fn cpu_from(pos: &[String], nums: &[u32]) -> Option<CpuId> {
    // `check cpuid 0x00870f12` — decode a raw CPUID.1.EAX value.
    if pos.first().map(String::as_str) == Some("cpuid") {
        return nums.first().map(|&eax| CpuId::from_cpuid(eax));
    }
    if nums.len() < 3 {
        return None;
    }
    Some(CpuId {
        family: nums[0] as u8,
        model: nums[1] as u8,
        stepping: nums[2] as u8,
    })
}

fn print_cpu(cpu: &CpuId) {
    println!(
        "CPU {:#04x}/{:#04x}/{:#04x}: {}",
        cpu.family,
        cpu.model,
        cpu.stepping,
        cpu.cpu_name()
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { usage() };
    let pos = positional(&args[1..]);
    let nums: Vec<u32> = pos.iter().filter_map(|a| parse_num(a)).collect();
    let dir = fw_dir(&args);

    match cmd.as_str() {
        "load" => {
            let mgr = UcodeManager::new();
            let mut total = 0usize;
            let files = if pos.is_empty() {
                container_files(&dir)
            } else {
                pos.iter().map(PathBuf::from).collect()
            };
            for f in files {
                match mgr.load_container_file(&f) {
                    Ok(n) => {
                        println!("{}: {} updates", f.display(), n);
                        total += n;
                    }
                    Err(e) => {
                        eprintln!("{}: {e}", f.display());
                        return ExitCode::FAILURE;
                    }
                }
            }
            println!("total: {total} updates");
            ExitCode::SUCCESS
        }
        "list" => {
            let mgr = manager_with_firmware(&dir);
            let updates = mgr.list_updates();
            println!("{} updates registered", updates.len());
            let mut best: std::collections::HashMap<u32, u32> = Default::default();
            for u in &updates {
                best.entry(u.cpu_signature)
                    .and_modify(|b| *b = (*b).max(u.patch_level))
                    .or_insert(u.patch_level);
            }
            let mut rows: Vec<_> = best.into_iter().collect();
            rows.sort();
            for (sig, patch) in rows {
                println!("sig {sig:#010x}: best patch {patch:#010x}");
            }
            ExitCode::SUCCESS
        }
        "check" => {
            let Some(cpu) = cpu_from(&pos, &nums) else {
                usage();
            };
            let mgr = manager_with_firmware(&dir);
            print_cpu(&cpu);
            match mgr.best_update(&cpu) {
                Some(u) => {
                    println!(
                        "best update: patch {:#010x} ({} bytes)",
                        u.patch_level,
                        u.data.len()
                    );
                    println!("needs update: {}", mgr.needs_update(&cpu));
                }
                None => println!("no microcode update for this CPU"),
            }
            ExitCode::SUCCESS
        }
        "current" => {
            let Some(cpu) = cpu_from(&pos, &nums) else {
                usage();
            };
            // nums layout for `current`: f m s patch date, or cpuid eax patch date
            let (patch, date) = if pos.first().map(String::as_str) == Some("cpuid") {
                (nums.get(1), nums.get(2))
            } else {
                (nums.get(3), nums.get(4))
            };
            let (Some(&patch), Some(&date)) = (patch, date) else {
                usage();
            };
            let mgr = manager_with_firmware(&dir);
            print_cpu(&cpu);
            mgr.set_current(cpu.signature(), patch, date);
            println!("current patch recorded: {patch:#010x}");
            println!("needs update: {}", mgr.needs_update(&cpu));
            ExitCode::SUCCESS
        }
        "recommend" => {
            let mgr = UcodeManager::new();
            println!("early load (initramfs): {}", mgr.early_load_enabled());
            println!("late load (runtime): {}", mgr.late_load_enabled());
            println!("initramfs: {}", mgr.initramfs_recommendation());
            ExitCode::SUCCESS
        }
        _ => usage(),
    }
}
