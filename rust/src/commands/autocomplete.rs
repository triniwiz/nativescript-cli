use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use regex::Regex;

use crate::ctx::Ctx;
use crate::fsx;
use crate::settings::home;
use crate::ui;

const START: &str = "###-begin-ns-completions-section-###";
const END: &str = "###-end-ns-completions-section-###";

const SCRIPT: &str = r#"if type complete &>/dev/null; then
  _nativescript.js_yargs_completions()
  {
    local cur_word args type_list
    cur_word="${COMP_WORDS[COMP_CWORD]}"
    args=("${COMP_WORDS[@]}")
    type_list=$(ns --get-yargs-completions "${args[@]}")
    COMPREPLY=( $(compgen -W "${type_list}" -- ${cur_word}) )
    if [ ${#COMPREPLY[@]} -eq 0 ]; then
      COMPREPLY=()
    fi
    return 0
  }
  complete -o bashdefault -o default -F _nativescript.js_yargs_completions ns
  complete -o bashdefault -o default -F _nativescript.js_yargs_completions tns
elif type compdef &>/dev/null; then
  _nativescript.js_yargs_completions()
  {
    local reply
    local si=$IFS
    IFS=$'\n' reply=($(COMP_CWORD="$((CURRENT-1))" COMP_LINE="$BUFFER" COMP_POINT="$CURSOR" ns --get-yargs-completions "${words[@]}"))
    IFS=$si
    _describe 'values' reply
  }
  compdef _nativescript.js_yargs_completions ns
  compdef _nativescript.js_yargs_completions tns
fi"#;

fn profiles() -> [PathBuf; 2] {
    [home().join(".bashrc"), home().join(".zshrc")]
}

fn rc_file() -> PathBuf {
    home().join(".nsrc")
}

fn loader() -> String {
    let file = rc_file().display().to_string().replace('\\', "/");
    format!(
        "\n###-ns-completion-start-###\nif [ -f {file} ]; then \n    source {file} \nfi\n###-ns-completion-end-###\n"
    )
}

fn read(path: &PathBuf) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn enabled() -> bool {
    profiles().iter().all(|p| read(p).contains(&loader()))
}

fn append(path: &PathBuf, text: &str) -> Result<()> {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    Ok(file.write_all(text.as_bytes())?)
}

fn write_rc() -> Result<()> {
    let path = rc_file();
    let existing = read(&path);
    if existing.contains(START) && existing.contains("ns --get-yargs-completions") {
        return Ok(());
    }
    let section = Regex::new(&format!(r"\n?{START}[\s\S]*{END}\n?"))?;
    let kept = section.replace(&existing, "").into_owned();
    fsx::write(&path, format!("{kept}\n{START}\n{SCRIPT}\n{END}\n"))
}

fn turn_on() -> Result<()> {
    if write_rc().is_err() {
        ui::info(format!(
            "Failed to update {}. Auto-completion may not work. ",
            rc_file().display()
        ));
        return Ok(());
    }
    for profile in profiles() {
        if !read(&profile).contains(&loader()) && append(&profile, &loader()).is_err() {
            ui::info(format!(
                "Unable to update {}. Command-line completion might not work.",
                profile.display()
            ));
            return Ok(());
        }
    }
    ui::info("Restart your shell to enable command auto-completion.");
    Ok(())
}

fn turn_off() -> Result<()> {
    let mut updated = false;
    for profile in profiles() {
        let text = read(&profile);
        let kept = text.replace(&loader(), "");
        if kept != text {
            fsx::write(&profile, kept)?;
            updated = true;
        }
    }
    if updated {
        ui::info("Restart your shell to disable command auto-completion.");
    }
    Ok(())
}

pub fn offer(_: &Ctx) -> Result<()> {
    if !ui::is_interactive() {
        return Ok(());
    }
    if enabled() {
        ui::info("Autocompletion is already enabled");
        return Ok(());
    }
    ui::info("If you are using bash or zsh, you can enable command-line completion.");
    if ui::confirm("Do you want to enable it now?", true) {
        turn_on()
    } else {
        turn_off()
    }
}

pub fn enable(_: &Ctx) -> Result<()> {
    if enabled() {
        ui::info("Autocompletion is already enabled.");
        return Ok(());
    }
    turn_on()
}

pub fn disable(_: &Ctx) -> Result<()> {
    if enabled() {
        return turn_off();
    }
    ui::info("Autocompletion is already disabled.");
    Ok(())
}

pub fn status(_: &Ctx) -> Result<()> {
    let state = if enabled() { "enabled" } else { "disabled" };
    ui::info(format!("Autocompletion is {state}."));
    Ok(())
}
