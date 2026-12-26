use anyhow::Result;

use crate::argv::{self, OptionType};
use crate::cleanup;
use crate::ctx::{Ctx, registry};
use crate::errors::{fail, fail_with_code};
use crate::proc::run;

const LIVE_CLI: &str = "@nativescript/edge-cli@latest";

/// What follows `live` on the command line; options of the CLI may come before it.
fn after_command(args: &[String]) -> &[String] {
    let mut at = 0;
    while let Some(arg) = args.get(at).filter(|a| a.starts_with('-')) {
        let takes_value = !arg.contains('=')
            && argv::kind_of(&registry().globals, arg).is_some_and(|k| k != OptionType::Boolean);
        at += 1;
        if takes_value && args.get(at).is_some_and(|value| !value.starts_with('-')) {
            at += 1;
        }
    }
    if args.get(at).is_none_or(|word| !word.eq_ignore_ascii_case("live")) {
        at = args.iter().position(|a| a == "live").unwrap_or(0);
    }
    args.get(at + 1..).unwrap_or_default()
}

/// `ns live` runs in the folder `--path` names, so the live CLI must not see that option.
fn forwarded(args: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let short = arg.strip_prefix("-p").and_then(|value| value.chars().next());
        if arg == "--" {
            out.push(arg.clone());
            out.extend(rest.by_ref().cloned());
        } else if arg == "--path" || arg == "-p" {
            rest.next();
        } else if !arg.starts_with("--path=")
            && !short.is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_')
        {
            out.push(arg.clone());
        }
    }
    if out.first().is_none_or(|first| first.starts_with('-')) {
        out.insert(0, "live".into());
    }
    out
}

pub fn live(ctx: &Ctx) -> Result<()> {
    let folder = ctx.base_dir();
    if !folder.exists() {
        return Err(fail(format!("The folder {} doesn't exist.", folder.display())));
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    cleanup::leave_interrupts_to_child();
    let status = run("npx")
        .args(["--yes", LIVE_CLI])
        .args(forwarded(after_command(&args)))
        .cwd(folder)
        .status()
        .map_err(|error| {
            fail(format!(
                "Couldn't run npx: {error:#}. Check that npm is installed and on your PATH."
            ))
        })?;
    match status {
        0 => Ok(()),
        code => Err(fail_with_code("", code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passed(line: &str) -> String {
        let args: Vec<String> = line.split(' ').map(Into::into).collect();
        forwarded(after_command(&args)).join(" ")
    }

    #[test]
    fn the_live_cli_gets_everything_but_the_folder() {
        assert_eq!(passed("live"), "live");
        assert_eq!(passed("live --name a --path b"), "live --name a");
        assert_eq!(passed("--path live live --name a"), "live --name a");
        assert_eq!(passed("--log trace LIVE open x -p b --path=c"), "open x");
        assert_eq!(passed("live open -- --path x"), "open -- --path x");
    }
}
