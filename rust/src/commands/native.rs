use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::{Captures, Regex};

use crate::ctx::Ctx;
use crate::errors::fail_with_help;
use crate::fsx;
use crate::ui;

pub fn usage(_: &Ctx) -> Result<()> {
    Err(fail_with_help(
        "Usage: ns native add [swift|objective-c|java|kotlin] [class name]",
    ))
}

pub fn never(ctx: &Ctx) -> Result<bool> {
    usage(ctx).map(|()| false)
}

pub fn one_name(ctx: &Ctx) -> Result<bool> {
    if ctx.args.len() != 1 {
        usage(ctx)?;
    }
    Ok(true)
}

fn enable_kotlin(resources: &Path) -> Result<()> {
    let path = resources.join("Android/gradle.properties");
    let Ok(text) = std::fs::read_to_string(&path) else {
        fsx::write(&path, "useKotlin=true\n")?;
        ui::info("Created gradle.properties with \"useKotlin=true\" property.");
        return Ok(());
    };
    let setting = Regex::new(r"(?m)^useKotlin\s*=\s*(true|false)$").unwrap();
    match setting.captures(&text).map(|c| c[1].to_string()).as_deref() {
        Some("true") => Ok(()),
        Some(_) => Err(fail_with_help("The useKotlin property is set to false. Stopping processing. Kotlin must be enabled in gradle.properties to use.")),
        None => {
            fsx::write(&path, format!("{text}\nuseKotlin=true\n"))?;
            ui::info("Added \"useKotlin=true\" property to gradle.properties.");
            Ok(())
        }
    }
}

fn jvm_source(package: &str, class: &str, kotlin: bool) -> String {
    let end = if kotlin { "" } else { ";" };
    let header = match package {
        "" => String::new(),
        package => format!("package {package};"),
    };
    let (kind, method) = if kotlin {
        ("class", "fun logMessage()")
    } else {
        ("public class", "public void logMessage()")
    };
    format!(
        "{header}
import android.util.Log{end}

{kind} {class} {{
    {method} {{
        Log.d(\"JS\", \"Hello from {class}!\"){end}
    }}
}}
"
    )
}

fn jvm(ctx: &Ctx, language: &str) -> Result<()> {
    let kotlin = language == "Kotlin";
    let name = ctx.arg(0).unwrap_or_default();
    let (package, class) = name.rsplit_once('.').unwrap_or(("", name));
    let resources = ctx.project()?.resources_dir();
    let mut path: PathBuf = resources.join("Android/src/main/java");
    path.extend(package.split('.'));
    path.push(format!("{class}.{}", if kotlin { "kt" } else { "java" }));
    if path.exists() {
        return Err(fail_with_help(format!(
            "{} file '{}' already exists.",
            language.to_lowercase(),
            path.display()
        )));
    }
    if kotlin {
        enable_kotlin(&resources)?;
    }
    fsx::write(&path, jvm_source(package, class, kotlin))?;
    ui::info(format!("{language} file '{}' generated successfully.", path.display()));
    Ok(())
}

pub fn java(ctx: &Ctx) -> Result<()> {
    jvm(ctx, "Java")
}

pub fn kotlin(ctx: &Ctx) -> Result<()> {
    jvm(ctx, "Kotlin")
}

fn must_be_new(path: &Path) -> Result<()> {
    if path.exists() {
        return Err(fail_with_help(format!(
            "Error: File '{}' already exists.",
            path.display()
        )));
    }
    Ok(())
}

fn ios_sources(ctx: &Ctx) -> Result<PathBuf> {
    Ok(ctx.project()?.resources_dir().join("iOS/src"))
}

pub fn swift(ctx: &Ctx) -> Result<()> {
    let class = ctx.arg(0).unwrap_or_default();
    let path = ios_sources(ctx)?.join(format!("{class}.swift"));
    must_be_new(&path)?;
    let source = format!(
        "import Foundation;
import os;

@objc class {class}: NSObject {{
    @objc func logMessage() {{
        os_log(\"Hello from {class} class!\")
    }}
}}"
    );
    fsx::write(&path, source)?;
    ui::info(format!("Swift file '{}' generated successfully.", path.display()));
    Ok(())
}

/// `None` when the header is already listed.
fn module_map(existing: &str, header: &str) -> Option<String> {
    let line = format!("header \"{header}\"");
    if !existing.contains("module LocalModule") {
        return Some(format!(
            "{existing}\n\nmodule LocalModule {{\n    {line}\n    export *\n}}"
        ));
    }
    if existing.contains(&line) {
        return None;
    }
    let module = Regex::new(r"module LocalModule \{\s*([^}]*?)\s*\}").unwrap();
    let updated = module.replace(existing, |c: &Captures| {
        format!("module LocalModule {{\n    {}\n    {line}\n}}", &c[1])
    });
    Some(updated.into_owned())
}

pub fn objective_c(ctx: &Ctx) -> Result<()> {
    let class = ctx.arg(0).unwrap_or_default();
    let dir = ios_sources(ctx)?;
    let implementation = dir.join(format!("{class}.m"));
    let header = dir.join(format!("{class}.h"));
    must_be_new(&implementation)?;
    must_be_new(&header)?;
    fsx::write(
        &implementation,
        format!(
            "#import \"{class}.h\"

@implementation {class}

- (void)logMessage {{
    NSLog(@\"Hello from {class} class!\");
}}

@end
"
        ),
    )?;
    fsx::write(
        &header,
        format!(
            "#import <Foundation/Foundation.h>

@interface {class} : NSObject

- (void)logMessage;

@end
"
        ),
    )?;
    let map = dir.join("module.modulemap");
    let header = format!("{class}.h");
    match module_map(&std::fs::read_to_string(&map).unwrap_or_default(), &header) {
        Some(text) => {
            fsx::write(&map, text)?;
            ui::info(format!(
                "Module map '{}' has been updated with the header '{header}'.",
                map.display()
            ));
        }
        None => ui::warn(format!("Header '{header}' is already added to the module map.")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_maps_grow_one_header_at_a_time() {
        let first = module_map("", "A.h").unwrap();
        let second = module_map(&first, "B.h").unwrap();
        assert_eq!(
            second.trim(),
            "module LocalModule {\n    header \"A.h\"\n    export *\n    header \"B.h\"\n}"
        );
        assert_eq!(module_map(&second, "A.h"), None);
    }

    #[test]
    fn jvm_sources_name_their_package() {
        assert!(jvm_source("a.b", "C", false).starts_with("package a.b;\nimport android.util.Log;"));
        assert!(jvm_source("", "C", true).contains("class C {\n    fun logMessage() {"));
    }
}
