use std::path::Path;

use super::pbx::{Dict, Item, quote};

const TYPES: [(&str, &str); 38] = [
    ("a", "archive.ar"),
    ("app", "wrapper.application"),
    ("appex", "wrapper.app-extension"),
    ("bundle", "wrapper.plug-in"),
    ("c", "sourcecode.c.c"),
    ("cc", "sourcecode.cpp.cpp"),
    ("cpp", "sourcecode.cpp.cpp"),
    ("cxx", "sourcecode.cpp.cpp"),
    ("c++", "sourcecode.cpp.cpp"),
    ("dylib", "compiled.mach-o.dylib"),
    ("framework", "wrapper.framework"),
    ("h", "sourcecode.c.h"),
    ("hh", "sourcecode.cpp.h"),
    ("hpp", "sourcecode.cpp.h"),
    ("hxx", "sourcecode.cpp.h"),
    ("h++", "sourcecode.cpp.h"),
    ("m", "sourcecode.c.objc"),
    ("mm", "sourcecode.cpp.objcpp"),
    ("markdown", "text"),
    ("mdimporter", "wrapper.cfbundle"),
    ("octest", "wrapper.cfbundle"),
    ("pch", "sourcecode.c.h"),
    ("plist", "text.plist.xml"),
    ("entitlements", "text.plist.entitlements"),
    ("png", "image.png"),
    ("sh", "text.script.sh"),
    ("swift", "sourcecode.swift"),
    ("tbd", "sourcecode.text-based-dylib-definition"),
    ("xcassets", "folder.assetcatalog"),
    ("xcconfig", "text.xcconfig"),
    ("xcdatamodel", "wrapper.xcdatamodel"),
    ("xcodeproj", "wrapper.pb-project"),
    ("xctest", "wrapper.cfbundle"),
    ("xib", "file.xib"),
    ("strings", "text.plist.strings"),
    ("modulemap", "sourcecode.module-map"),
    ("storyboard", "file.storyboard"),
    ("xcframework", "wrapper.xcframework"),
];

const DYLIB: &str = "compiled.mach-o.dylib";
const TBD: &str = "sourcecode.text-based-dylib-definition";
const FRAMEWORK: &str = "wrapper.framework";

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub target: Option<String>,
    pub basename: Option<String>,
    pub explicit_type: Option<&'static str>,
    pub custom_framework: bool,
    pub no_link: bool,
    pub embed: bool,
    pub sign: bool,
    pub weak: bool,
}

/// A file on its way into the project.
#[derive(Debug, Clone)]
pub struct File {
    pub basename: String,
    pub path: String,
    pub kind: &'static str,
    pub explicit: bool,
    pub group: &'static str,
    source_tree: &'static str,
    attributes: Vec<&'static str>,
}

pub fn extension(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
}

fn basename(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or_default().into()
}

impl File {
    pub fn new(path: &str, options: &Options) -> Self {
        let mut name = options.basename.clone().unwrap_or_else(|| basename(path));
        let detected = TYPES
            .iter()
            .find(|(e, _)| *e == extension(path))
            .map_or("unknown", |(_, kind)| kind);
        let kind = options.explicit_type.unwrap_or(detected);
        if options.explicit_type.is_some()
            && let Some((extension, _)) = TYPES.iter().find(|(_, k)| *k == kind)
        {
            name = format!("{name}.{extension}");
        }
        let group = match detected {
            _ if name.ends_with(".xcdatamodeld") => "Sources",
            _ if options.custom_framework && options.embed => "Embed Frameworks",
            "archive.ar" | DYLIB | TBD | FRAMEWORK | "wrapper.xcframework" => "Frameworks",
            "sourcecode.c.h" | "sourcecode.cpp.h" | "sourcecode.module-map" => "Resources",
            kind if kind.starts_with("sourcecode.") => "Sources",
            _ => "Resources",
        };
        let system = match detected {
            _ if options.custom_framework => None,
            DYLIB | TBD => Some("usr/lib"),
            FRAMEWORK => Some("System/Library/Frameworks"),
            _ => None,
        };
        let mut attributes = vec![];
        if options.weak {
            attributes.push("Weak");
        }
        if options.embed && options.sign {
            attributes.push("CodeSignOnCopy");
        }
        Self {
            path: match system {
                Some(dir) => format!("{dir}/{}", basename(path)),
                None => path.into(),
            },
            basename: name,
            kind,
            explicit: options.explicit_type.is_some(),
            group,
            source_tree: match system {
                _ if options.explicit_type.is_some() => "BUILT_PRODUCTS_DIR",
                Some(_) => "SDKROOT",
                None => "\"<group>\"",
            },
            attributes,
        }
    }

    pub fn is_header(&self) -> bool {
        self.kind.ends_with(".h")
    }

    pub fn is_source(&self) -> bool {
        self.group == "Sources"
    }

    fn has_encoding(&self) -> bool {
        matches!(
            self.kind,
            "text" | "text.plist.xml" | "text.script.sh" | "text.xcconfig" | "text.plist.strings"
        ) || (self.kind.starts_with("sourcecode.")
            && !matches!(self.kind, TBD | "sourcecode.module-map"))
    }

    pub fn reference(&self) -> Dict {
        let mut object = Dict::default()
            .with("isa", "PBXFileReference")
            .with("name", quote(&self.basename))
            .with("path", quote(&self.path))
            .with("sourceTree", self.source_tree);
        if self.has_encoding() {
            object.set("fileEncoding", "4");
        }
        let key = if self.explicit { "explicitFileType" } else { "lastKnownFileType" };
        object.set(key, quote(self.kind));
        object.with("includeInIndex", "0")
    }

    pub fn build_file(&self, reference: &str) -> Dict {
        let object = Dict::default()
            .with("isa", "PBXBuildFile")
            .with_reference("fileRef", reference, &self.basename);
        if self.attributes.is_empty() {
            return object;
        }
        let attributes: Vec<Item> = self.attributes.iter().map(|a| Item::text(*a)).collect();
        object.with("settings", Dict::default().with("ATTRIBUTES", attributes))
    }

    pub fn comment(&self) -> String {
        format!("{} in {}", self.basename, self.group)
    }
}
