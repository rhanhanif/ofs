//! Builds the user programs that the kernel embeds and runs.
//!
//! The kernel needs a real ELF64 image to load, and the images are assembler
//! programs, so they are assembled and linked here rather than in the kernel's
//! own build. Doing it in a build script keeps `cargo build` in `kernel/`
//! self-contained: the same command that compiles the kernel also produces the
//! images it embeds.
//!
//! `nasm` and `ld` are host tools. OFS has no runtime dependencies, but building
//! it does need a toolchain — the same two programs the boot code already needs.

use std::path::PathBuf;
use std::process::Command;

const PROGRAMS: [&str; 20] = [
    "init",
    "rogue",
    "fork",
    "exec",
    "exec-child",
    "fs",
    "sh",
    "ttyread",
    "pipe",
    "thread",
    "threadfault",
    "cow",
    "pagegap",
    "pageoutside",
    "smp",
    "stress",
    "stresschild",
    "vm",
    "vmchild",
    "linux",
];

fn run(program: &str, args: &[&str]) {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("cannot run {program}: {error}"));

    if !output.status.success() {
        panic!(
            "{program} failed with {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Assembles the application-processor trampoline to a flat binary.
///
/// It is real-mode code that is copied to a page and jumped into by a CPU the
/// firmware has just started, so it cannot be an object file: it has to be a
/// blob whose first byte is where the CPU lands. `nasm -f bin` produces exactly
/// that, and the kernel includes it with `include_bytes!` (`specs/smp.md` M11).
fn build_trampoline(out: &std::path::Path) {
    let source = "src/cpu/trampoline.asm";
    let binary = out.join("trampoline.bin");
    println!("cargo:rerun-if-changed={source}");
    run(
        "nasm",
        &[
            "-f",
            "bin",
            "-o",
            binary.to_str().expect("OUT_DIR is valid UTF-8"),
            source,
        ],
    );
}

/// The stress loop's target, in 100 Hz ticks, from `OFS_STRESS_SECONDS`.
///
/// A default build gets a second: every boot should walk the loop's paths, and
/// the hour is something a run asks for (`specs/resilience.md` R13). The number is
/// a build-time constant rather than a runtime one because it is assembled into the
/// image, and the log prints the target the image was built with so "60 s" cannot
/// be mistaken for an hour.
fn stress_ticks() -> u32 {
    let seconds = std::env::var("OFS_STRESS_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(1);
    if seconds == 0 || seconds > 24 * 3600 {
        panic!("OFS_STRESS_SECONDS must be between 1 and 86400");
    }
    // The kernel prints the target the image was built with, so it has to know the
    // same number the assembler was given (`specs/resilience.md` R13).
    println!("cargo:rustc-env=OFS_STRESS_SECONDS={seconds}");
    seconds * 100
}

fn main() {
    // Reads OFS_STRESS_SECONDS once, so the assembler and the kernel are given the
    // same target.
    println!("cargo:rerun-if-env-changed=OFS_STRESS_SECONDS");
    let _ = stress_ticks();

    // OUT_DIR is where the compiler expects generated inputs to live; the kernel
    // includes these by consecutive absolute path.
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is always set by cargo"));
    let linker = "../user/linker.ld";
    println!("cargo:rerun-if-changed={linker}");

    build_trampoline(&out);

    for name in PROGRAMS {
        let source = format!("../user/{name}.asm");
        let object = out.join(format!("{name}.o"));
        let elf = out.join(format!("{name}.elf"));

        println!("cargo:rerun-if-changed={source}");

        // The stress program is the only one whose target is a build parameter.
        // Everything else is assembled without a `-d`, which is what keeps the
        // default and the hour run the same source.
        let mut nasm = vec!["-f", "elf64"];
        let ticks;
        if name == "stress" {
            ticks = format!("STRESS_TICKS={}", stress_ticks());
            nasm.push("-d");
            nasm.push(&ticks);
        }
        nasm.push("-o");
        nasm.push(object.to_str().expect("OUT_DIR is valid UTF-8"));
        nasm.push(&source);
        run("nasm", &nasm);

        run(
            "ld",
            &[
                "-T",
                linker,
                // Without this, ld notes a missing .note.GNU-stack and asks for an
                // executable stack. Nothing here uses one.
                "-z",
                "noexecstack",
                "-o",
                elf.to_str().expect("OUT_DIR is valid UTF-8"),
                object.to_str().expect("OUT_DIR is valid UTF-8"),
            ],
        );
    }
}
