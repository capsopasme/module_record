//! recctl — low-power voice recorder daemon + CLI for KernelSU Next (Android 12+, arm64).
//!
//! No third-party crates: libopus is linked statically, AAudio and TEN VAD are dlopen()ed, so
//! the whole program type-checks and its pipeline runs on a Linux host for testing.

mod audio;
mod cli;
mod codec;
mod config;
mod daemon;
mod json;
mod log;
mod mic;
mod notify;
mod paths;
mod pipeline;
mod power;
mod recorder;
mod state;
mod storage;
mod sys;
mod timefmt;
mod vad;
mod wav;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(cli::main(args));
}
