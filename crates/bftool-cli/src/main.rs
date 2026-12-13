//! bftool —— 纯 Rust 跨盘原子压缩备份命令行工具。

use anyhow::Result;
use clap::Parser;

mod cli;
mod terminal_reporter;

fn main() -> Result<()> {
    #[cfg(windows)]
    enable_utf8_console();

    let args = cli::Cli::parse();
    let reporter = terminal_reporter::TerminalReporter::new();
    cli::dispatch(args, &reporter)
}

#[cfg(windows)]
fn enable_utf8_console() {
    unsafe {
        let _ = SetConsoleOutputCP(65001);
        let _ = SetConsoleCP(65001);
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleOutputCP(wCodePageID: u32) -> i32;
    fn SetConsoleCP(wCodePageID: u32) -> i32;
}
