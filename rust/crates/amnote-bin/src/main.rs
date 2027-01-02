//! AM·Note 二合一主入口：`amnote-core serve`（门户 HTTP 服务）与 `amnote`（15 条 CLI 子命令 + `mcp` stdio 服务）。

mod cli_cmds;
mod client;
mod common;
mod mcp;
mod offline;
mod serve_cmd;
mod source;

#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::process;

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    let code = if args.get(1).and_then(|s| s.to_str()) == Some("serve") {
        serve_cmd::run_serve(&args[2..])
    } else {
        cli_cmds::run_cli(args)
    };
    process::exit(code);
}
