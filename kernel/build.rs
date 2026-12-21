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

const PROGRAMS: [&str; 14] = [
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

fn main() {
    // OUT_DIR is where the compiler expects generated inputs to live; the kernel
    // includes these by consecutive absolute path.
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is always set by cargo"));
    let linker = "../user/linker.ld";
    println!("cargo:rerun-if-changed={linker}");

    for name in PROGRAMS {
        let source = format!("../user/{name}.asm");
        let object = out.join(format!("{name}.o"));
        let elf = out.join(format!("{name}.elf"));

        println!("cargo:rerun-if-changed={source}");

        run(
            "nasm",
            &[
                "-f",
                "elf64",
                "-o",
                object.to_str().expect("OUT_DIR is valid UTF-8"),
                &source,
            ],
        );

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
