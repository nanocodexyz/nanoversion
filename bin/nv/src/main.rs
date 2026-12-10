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
  nv resolve [--ours|--theirs] [PATH...] [--json]
  nv log [PATH] [--rev REV] [--limit N] [--server URL] [--json]
  nv blame PATH [--rev REV] [--server URL] [--json]
  nv cat REV PATH [--server URL]
  nv ls [REV] [PATH] [--server URL] [-r|--recursive] [--json]
  nv grep PATTERN [REV] [PATH] [--server URL] [-i|--ignore-case] [--limit N] [--json]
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
  nv completions bash|zsh|fish
  nv --version | -V
  nv <command> --help | -h
  NV_SERVER selects a default server; NV_TOKEN or ~/.config/nv/tokens (NV_TOKENS_FILE) authorizes requests";

fn subcommand_usage(command: &str) -> Option<&'static str> {
    match command {
        "clone" => Some(
            "usage: nv clone URL DIR [--sparse dir1,dir2] [--ref main] [--objects TIER_URL] [--cache-bytes-max N] [--json]

Clone a repository into DIR.",
        ),
        "init" => Some(
            "usage: nv init URL [DIR] [--ref main] [-m MSG] [--no-push] [--json]

Initialize a repository working copy in DIR (default '.').",
        ),
        "status" => Some(
            "usage: nv status [--json]

Show local working copy modifications.",
        ),
        "diff" => Some(
            "usage: nv diff [FROM [TO]] [--server URL] [--stat] [--json]

Show unified diff or --stat summary for local changes or between revisions.",
        ),
        "commit" => Some(
            "usage: nv commit -m MSG [--json]

Record working copy edits as a pending changeset.",
        ),
        "land" => Some(
            "usage: nv land [--ref REF] [-m MSG] [--json]

Land pending or working copy changes onto REF (default: tracked ref).",
        ),
        "sync" => Some(
            "usage: nv sync [--json]

Advance the working copy to the latest head of its tracked ref.",
        ),
        "switch" => Some(
            "usage: nv switch REF [--create|-c] [--from REV] [--json]

Switch the working copy to REF (create it with -c from REV).",
        ),
        "reset" => Some(
            "usage: nv reset [REV] [--hard] [--json]

Drop pending changesets or move working copy base to REV (--hard discards local edits).",
        ),
        "resolve" => Some(
            "usage: nv resolve [--ours|--theirs] [PATH...] [--json]

Resolve working copy conflicts against upstream head.
  default   write <<<<<<< ours / ======= / >>>>>>> theirs markers and advance base
  --ours    keep local content for conflicting paths and advance base
  --theirs  accept upstream content for conflicting paths and advance base",
        ),
        "log" => Some(
            "usage: nv log [PATH] [--rev REV] [--limit N] [--server URL] [--json]

Show changeset history for the repository or a path.",
        ),
        "blame" => Some(
            "usage: nv blame PATH [--rev REV] [--server URL] [--json]

Show line-by-line changeset attribution for PATH.",
        ),
        "cat" => Some(
            "usage: nv cat REV PATH [--server URL]

Print file contents at REV.",
        ),
        "ls" => Some(
            "usage: nv ls [REV] [PATH] [--server URL] [-r|--recursive] [--json]

List entries at REV (default: . or main).",
        ),
        "grep" => Some(
            "usage: nv grep PATTERN [REV] [PATH] [--server URL] [-i|--ignore-case] [--limit N] [--json]

Search text files at REV (default: . or main) without a local checkout.",
        ),
        "show" => Some(
            "usage: nv show [REV] [--server URL] [--stat] [--json]

Show changeset metadata and diff.",
        ),
        "refs" => Some(
            "usage: nv refs [PREFIX] [--server URL] [--json]

List refs on the server.",
        ),
        "cas" => Some(
            "usage: nv cas REF EXPECTED NEW [--server URL] [--json]

Compare-and-swap REF atomically (use 'none' when unset).",
        ),
        "branch" => Some(
            "usage: nv branch [NAME] [--from REV] [--server URL] [--json]

List refs or create NAME pointing at REV.",
        ),
        "merge-base" => Some(
            "usage: nv merge-base A B [--server URL] [--json]

Find the merge base of revisions A and B.",
        ),
        "is-ancestor" => Some(
            "usage: nv is-ancestor ANCESTOR DESCENDANT [--server URL] [--json]

Exit 0 if ANCESTOR is an ancestor of DESCENDANT, else exit 1.",
        ),
        "rebase" => Some(
            "usage: nv rebase CHANGE ONTO [--land REF] [--server URL] [--json]

Rebase CHANGE onto ONTO on the server.",
        ),
        "merge" => Some(
            "usage: nv merge BASE HEAD [--onto TARGET] [--land REF] -m MSG [--server URL] [--json]

Merge changes on the server.",
        ),
        "info" => Some(
            "usage: nv info [--server URL] [--json]

Show working copy or server info.",
        ),
        "write" => Some(
            "usage: nv write [--server URL] [--ref main] [--parent REV] [--no-land]
                [--put PATH=LOCAL]... [--exec PATH=LOCAL]... [--link PATH=TARGET]... [--delete PATH]...
                -m MSG [--json]

Write and optionally land edits directly on the server without a local checkout.",
        ),
        "completions" => Some(
            "usage: nv completions bash|zsh|fish

Print shell completions for nv.",
        ),
        "help" => Some(USAGE),
        _ => None,
    }
}

fn wants_help(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            return false;
        }
        if arg == "-h" || arg == "--help" {
            return true;
        }
    }
    false
}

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
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("help") => {
            match raw_args.get(1).map(String::as_str) {
                None => println!("{USAGE}"),
                Some(target) => match subcommand_usage(target) {
                    Some(text) => println!("{text}"),
                    None => return Err(NvError::Usage(format!("unknown command '{target}'\n{USAGE}"))),
                },
            }
            return Ok(());
        }
        Some("--version" | "-V") => {
            println!("nv {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    if let Some(command) = raw_args.first().map(String::as_str)
        && wants_help(&raw_args[1..])
    {
        return match subcommand_usage(command) {
            Some(text) => {
                println!("{text}");
                Ok(())
            }
            None => Err(NvError::Usage(format!("unknown command '{command}'\n{USAGE}"))),
        };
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
        (Some("resolve"), paths) => local::resolve_conflicts(paths, &parsed),
        (Some("log"), []) => ops::log(None, &parsed),
        (Some("log"), [path]) => ops::log(Some(path), &parsed),
        (Some("blame"), [path]) => ops::blame(path, &parsed),
        (Some("cat"), [revision, path]) => ops::cat(revision, path, &parsed),
        (Some("write"), []) => ops::write(&parsed, USAGE),
        (Some("ls"), []) => ops::ls(None, None, &parsed),
        (Some("ls"), [rev]) => ops::ls(Some(rev), None, &parsed),
        (Some("ls"), [rev, path]) => ops::ls(Some(rev), Some(path), &parsed),
        (Some("grep"), [pattern]) => ops::grep(pattern, None, None, &parsed),
        (Some("grep"), [pattern, rev]) => ops::grep(pattern, Some(rev), None, &parsed),
        (Some("grep"), [pattern, rev, path]) => ops::grep(pattern, Some(rev), Some(path), &parsed),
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
        (Some("completions"), [shell]) => ops::completions(shell),
        _ => Err(NvError::Usage(USAGE.to_string())),
    }
}
