mod args;
mod error;
mod ignore;
mod json;
mod local;
mod ops;
mod remote;
mod state;
mod work;

use error::NvError;

const USAGE: &str = "usage:
  nv clone URL DIR [--sparse dir1,dir2] [--ref main] [--objects TIER_URL] [--cache-bytes-max N] [--json]
  nv init URL [DIR] [--ref main] [-m MSG] [--no-push] [--json]
  nv status [--json]
  nv diff [FROM [TO]] [--server URL] [--stat] [--json]
  nv commit -m MSG [--json]
  nv land [--ref REF] [-m MSG] [--json]
  nv sync [--json]
  nv switch REF [--create|-c] [--from REV] [--json]
  nv reset [REV] [--hard] [--json]
  nv log [PATH] [--rev REV] [--limit N] [--server URL] [--json]
  nv blame PATH [--rev REV] [--server URL] [--json]
  nv cat REV PATH [--server URL]
  nv ls [REV] [PATH] [--server URL] [-r|--recursive] [--json]
  nv show [REV] [--server URL] [--stat] [--json]
  nv refs [PREFIX] [--server URL] [--json]
  nv cas REF EXPECTED NEW [--server URL] [--json]
  nv branch [NAME] [--from REV] [--server URL] [--json]
  nv merge-base A B [--server URL] [--json]
  nv is-ancestor ANCESTOR DESCENDANT [--server URL] [--json]
  nv rebase CHANGE ONTO [--land REF] [--server URL] [--json]
  nv merge BASE HEAD [--onto TARGET] [--land REF] -m MSG [--server URL] [--json]
  nv info [--server URL] [--json]
  nv write [--server URL] [--ref main] [--parent REV] [--no-land]
           [--put PATH=LOCAL]... [--exec PATH=LOCAL]... [--link PATH=TARGET]... [--delete PATH]...
           -m MSG [--json]
    stdin edits (when no --put/--exec/--link/--delete flags):
      'put PATH LENGTH [file|exec|link]' newline, LENGTH bytes, newline; or 'delete PATH'
  NV_SERVER selects a default server; NV_TOKEN or ~/.config/nv/tokens (NV_TOKENS_FILE) authorizes requests";

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(error) = run(&raw_args) {
        match error {
            NvError::Exit(code) => std::process::exit(code),
            NvError::Usage(message) => {
                eprintln!("nv: {message}");
                std::process::exit(2);
            }
            other => {
                eprintln!("nv: {other}");
                std::process::exit(1);
            }
        }
    }
}

fn run(raw_args: &[String]) -> Result<(), NvError> {
    match raw_args.first().map(String::as_str) {
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("--version" | "-V") => {
            println!("nv {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    let parsed = args::parse(raw_args.get(1..).unwrap_or_default())?;
    let positional: Vec<&str> = parsed.positional.iter().map(String::as_str).collect();
    match (raw_args.first().map(String::as_str), positional.as_slice()) {
        (Some("clone"), [url, directory]) => local::clone(url, directory, &parsed),
        (Some("init"), [url]) => local::init(url, ".", &parsed),
        (Some("init"), [url, directory]) => local::init(url, directory, &parsed),
        (Some("status"), []) => local::status(&parsed),
        (Some("diff"), []) => local::diff_local(&parsed),
        (Some("diff"), [rev]) => ops::diff_remote(None, rev, &parsed),
        (Some("diff"), [from, to]) => ops::diff_remote(Some(from), to, &parsed),
        (Some("commit"), []) => local::commit(parsed.require("m", USAGE)?, &parsed),
        (Some("land"), []) => local::land(&parsed),
        (Some("sync"), []) => local::sync(&parsed),
        (Some("switch"), [ref_name]) => local::switch(ref_name, &parsed),
        (Some("reset"), []) => local::reset(None, &parsed),
        (Some("reset"), [rev]) => local::reset(Some(rev), &parsed),
        (Some("log"), []) => ops::log(None, &parsed),
        (Some("log"), [path]) => ops::log(Some(path), &parsed),
        (Some("blame"), [path]) => ops::blame(path, &parsed),
        (Some("cat"), [revision, path]) => ops::cat(revision, path, &parsed),
        (Some("write"), []) => ops::write(&parsed, USAGE),
        (Some("ls"), []) => ops::ls(None, None, &parsed),
        (Some("ls"), [rev]) => ops::ls(Some(rev), None, &parsed),
        (Some("ls"), [rev, path]) => ops::ls(Some(rev), Some(path), &parsed),
        (Some("show"), []) => ops::show(None, &parsed),
        (Some("show"), [rev]) => ops::show(Some(rev), &parsed),
        (Some("refs"), []) => ops::refs("", &parsed),
        (Some("refs"), [prefix]) => ops::refs(prefix, &parsed),
        (Some("cas"), [ref_name, expected, new]) => ops::cas(ref_name, expected, new, &parsed),
        (Some("branch"), []) => ops::branch(None, &parsed),
        (Some("branch"), [name]) => ops::branch(Some(name), &parsed),
        (Some("merge-base"), [a, b]) => ops::merge_base(a, b, &parsed),
        (Some("is-ancestor"), [ancestor, descendant]) => ops::is_ancestor(ancestor, descendant, &parsed),
        (Some("rebase"), [change, onto]) => ops::rebase(change, onto, &parsed),
        (Some("merge"), [base, head]) => ops::merge(base, head, &parsed, USAGE),
        (Some("info"), []) => ops::info(&parsed),
        _ => Err(NvError::Usage(USAGE.to_string())),
    }
}
