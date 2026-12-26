use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::pbx::{self, Dict, Item, Node, quote, unquote};
use super::pbxfile::{File, Options, extension};
use crate::fsx;

pub const APP_EXTENSION: &str = "com.apple.product-type.app-extension";
pub const WATCH_APP: &str = "com.apple.product-type.application.watchapp2";
pub const WATCH_EXTENSION: &str = "com.apple.product-type.watchkit2-extension";

const INHERITED: &str = "\"$(inherited)\"";
const GROUP_KINDS: [&str; 2] = ["PBXGroup", "PBXVariantGroup"];
const GROUP_IDS: &str = ".ns-build-pbxgroup-data.json";

/// The kinds of target `addTarget` knows, by the names plugins use for them.
fn product_type(target_type: &str) -> Option<&'static str> {
    Some(match target_type {
        "application" => "com.apple.product-type.application",
        "app_extension" => APP_EXTENSION,
        "bundle" => "com.apple.product-type.bundle",
        "command_line_tool" => "com.apple.product-type.tool",
        "dynamic_library" => "com.apple.product-type.library.dynamic",
        "framework" => "com.apple.product-type.framework",
        "static_library" => "com.apple.product-type.library.static",
        "unit_test_bundle" => "com.apple.product-type.bundle.unit-test",
        "watch_app" => WATCH_APP,
        "watch_extension" => WATCH_EXTENSION,
        _ => return None,
    })
}

fn product_file_type(target_type: &str) -> &'static str {
    match target_type {
        "application" | "watch_app" => "wrapper.application",
        "app_extension" | "watch_extension" => "wrapper.app-extension",
        "bundle" => "wrapper.plug-in",
        "framework" => "wrapper.framework",
        "static_library" => "archive.ar",
        "unit_test_bundle" => "wrapper.cfbundle",
        _ => "compiled.mach-o.dylib",
    }
}

#[derive(Debug, Clone, Default)]
pub struct Group<'a> {
    pub id: Option<String>,
    pub in_main: bool,
    pub target: Option<&'a str>,
}

/// Which target something goes to, and what it is called.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub id: String,
    pub name: String,
    pub product_type: String,
}

pub struct XcodeProject {
    pub path: PathBuf,
    root: Dict,
    group_ids: Option<Map<String, Value>>,
}

fn search_path(path: &str) -> String {
    quote(&format!("\"{path}\""))
}

impl XcodeProject {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.into(),
            root: pbx::parse(&fsx::read_text(path)?)?,
            group_ids: None,
        })
    }

    pub fn save(&self) -> Result<()> {
        if let Some(ids) = &self.group_ids {
            let text = fsx::to_json(&Value::Object(ids.clone()), "  ");
            fsx::write(&self.source_root().join(GROUP_IDS), text)?;
        }
        fsx::write(&self.path, pbx::print(&self.root))
    }

    /// The folder relative paths in the project start from.
    pub fn source_root(&self) -> PathBuf {
        self.path.ancestors().nth(2).unwrap_or(&self.path).into()
    }

    pub fn section(&self, kind: &str) -> Option<&Dict> {
        self.root.dict("objects")?.dict(kind)
    }

    pub fn section_mut(&mut self, kind: &str) -> &mut Dict {
        self.root.dict_mut("objects").dict_mut(kind)
    }

    fn objects(&self, kind: &str) -> impl Iterator<Item = (&str, &Dict)> {
        self.section(kind).into_iter().flat_map(Dict::dicts)
    }

    pub fn new_id(&self) -> String {
        let mut bytes = [0u8; 12];
        getrandom::fill(&mut bytes).expect("the system provides randomness");
        fsx::hex(&bytes).to_uppercase()
    }

    fn insert(&mut self, kind: &str, id: &str, comment: &str, object: Dict) {
        self.section_mut(kind).set_commented(id, comment, object);
    }

    fn project_id(&self) -> String {
        self.objects("PBXProject")
            .next()
            .map_or(String::new(), |(id, _)| id.into())
    }

    fn project(&self) -> Option<&Dict> {
        self.objects("PBXProject").next().map(|(_, project)| project)
    }

    pub fn project_mut(&mut self) -> &mut Dict {
        let id = self.project_id();
        self.section_mut("PBXProject").dict_mut(&id)
    }

    pub fn targets(&self) -> Vec<Target> {
        self.objects("PBXNativeTarget")
            .map(|(id, target)| Target {
                id: id.into(),
                name: unquote(target.text("name")),
                product_type: unquote(target.text("productType")),
            })
            .collect()
    }

    pub fn target(&self, name: &str) -> Option<Target> {
        self.targets().into_iter().find(|t| t.name == name)
    }

    pub fn target_mut(&mut self, id: &str) -> &mut Dict {
        self.section_mut("PBXNativeTarget").dict_mut(id)
    }

    pub fn first_target(&self) -> Option<String> {
        let first = self.project()?.items("targets").first()?;
        Some(first.value.text().into())
    }

    /// The name the main app is built under.
    pub fn product_name(&self) -> String {
        self.objects("XCBuildConfiguration")
            .filter_map(|(_, config)| config.dict("buildSettings")?.get("PRODUCT_NAME"))
            .map(|name| unquote(name.text()))
            .find(|name| !name.is_empty())
            .unwrap_or_default()
    }

    fn configurations(&self, list: &str) -> Vec<String> {
        self.section("XCConfigurationList")
            .and_then(|s| s.dict(list))
            .map_or(vec![], |list| list.items("buildConfigurations").to_vec())
            .iter()
            .map(|i| i.value.text().to_string())
            .collect()
    }

    pub fn target_configurations(&self, target: &str) -> Vec<String> {
        self.section("PBXNativeTarget")
            .and_then(|s| s.dict(target))
            .map_or(vec![], |t| self.configurations(t.text("buildConfigurationList")))
    }

    fn project_configurations(&self) -> Vec<String> {
        self.project()
            .map_or(vec![], |p| self.configurations(p.text("buildConfigurationList")))
    }

    fn product_configurations(&self, product: &str) -> Vec<String> {
        self.objects("XCBuildConfiguration")
            .filter(|(_, config)| {
                config
                    .dict("buildSettings")
                    .is_some_and(|s| unquote(s.text("PRODUCT_NAME")) == product)
            })
            .map(|(id, _)| id.into())
            .collect()
    }

    fn settings_mut(&mut self, configuration: &str) -> &mut Dict {
        self.section_mut("XCBuildConfiguration")
            .dict_mut(configuration)
            .dict_mut("buildSettings")
    }

    pub fn configuration(&self, id: &str) -> Option<(&str, &Dict)> {
        let config = self.section("XCBuildConfiguration")?.dict(id)?;
        Some((config.text("name"), config.dict("buildSettings")?))
    }

    /// Sets a build setting on every configuration of a product, or only on the one named.
    pub fn set_product_setting(
        &mut self,
        product: &str,
        build: Option<&str>,
        name: &str,
        value: impl Into<Node>,
    ) {
        let value = value.into();
        for id in self.product_configurations(product) {
            let matches = self
                .configuration(&id)
                .is_some_and(|(name, _)| build.is_none_or(|b| unquote(name) == b));
            if matches {
                self.settings_mut(&id).set(&quote(name), value.clone());
            }
        }
    }

    pub fn product_setting(&self, product: &str, name: &str) -> Option<&Node> {
        let id = self.product_configurations(product).into_iter().next()?;
        self.section("XCBuildConfiguration")?
            .dict(&id)?
            .dict("buildSettings")?
            .get(name)
    }

    pub fn set_target_setting(&mut self, target: Option<&str>, name: &str, value: &str) {
        let ids: Vec<String> = match target {
            Some(target) => self.target_configurations(target),
            None => self.objects("XCBuildConfiguration").map(|(id, _)| id.into()).collect(),
        };
        for id in ids {
            self.settings_mut(&id).set(name, value);
        }
    }

    fn append_setting(&mut self, product: &str, name: &str, value: String) {
        for id in self.product_configurations(product) {
            let list = self.settings_mut(&id).list_mut(name);
            if list.is_empty() {
                list.push(Item::text(INHERITED));
            }
            if !list.iter().any(|i| i.is(&value)) {
                list.push(Item::text(value.clone()));
            }
        }
    }

    pub fn add_header_search_path(&mut self, path: &Path, product: Option<&str>) {
        let relative = match path.is_absolute() {
            true => fsx::relative(&self.source_root(), path),
            false => path.into(),
        };
        let product = product.map_or_else(|| self.product_name(), String::from);
        let value = search_path(&format!("$(SRCROOT)/{}", relative.display()));
        self.append_setting(&product, "HEADER_SEARCH_PATHS", value);
    }

    /// Replaces the linker flags that embed the app's metadata.
    pub fn set_metadata_section(&mut self, metadata: &str) {
        let directive = regex::Regex::new(
            r#"-sectcreate\s+__DATA\s+__TNSMetadata\s+(?:\\"(?:[^"\\]|\\[\s\S])*?\\"|"(?:[^"\\]|\\[\s\S])*?"|[^\s"\\]+)"#,
        )
        .unwrap();
        for id in self.product_configurations(&self.product_name()) {
            let list = self.settings_mut(&id).list_mut("OTHER_LDFLAGS");
            for item in list.iter_mut() {
                let Node::Text(text) = &item.value else { continue };
                if directive.is_match(text) {
                    item.value = directive.replace_all(text, "").trim().into();
                }
            }
            list.retain(|i| !i.value.text().trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace()).is_empty());
            if list.is_empty() {
                list.push(Item::text(INHERITED));
            }
            list.push(Item::text(quote(&format!(
                "-sectcreate __DATA __TNSMetadata \"{metadata}\""
            ))));
        }
    }

    pub fn group_id(&self, name: &str) -> Option<String> {
        self.objects("PBXGroup")
            .find(|(id, _)| {
                self.section("PBXGroup")
                    .is_some_and(|s| unquote(s.comment(id)) == name)
            })
            .map(|(id, _)| id.into())
    }

    fn find_group(&self, name: &str) -> Option<String> {
        GROUP_KINDS.iter().find_map(|kind| {
            self.objects(kind)
                .find(|(_, group)| unquote(group.text("name")) == name)
                .map(|(id, _)| id.into())
        })
    }

    pub fn group_children(&self, id: &str) -> &[Item] {
        GROUP_KINDS
            .iter()
            .find_map(|kind| self.section(kind)?.dict(id))
            .map_or(&[], |group| group.items("children"))
    }

    fn add_to_main_group(&mut self, id: &str, name: &str) {
        let main = self.project().map_or(String::new(), |p| p.text("mainGroup").into());
        if self.section("PBXGroup").is_some_and(|s| s.contains(&main)) {
            self.section_mut("PBXGroup")
                .dict_mut(&main)
                .list_mut("children")
                .push(Item::reference(id, name));
        }
    }

    fn add_to_group(&mut self, group: &str, reference: &str, comment: &str) {
        let id = self.group_id(group).unwrap_or_else(|| {
            let id = self.new_id();
            self.create_group(&id, "PBXGroup", group, vec![]);
            self.add_to_main_group(&id, group);
            id
        });
        self.section_mut("PBXGroup")
            .dict_mut(&id)
            .list_mut("children")
            .push(Item::reference(reference, comment));
    }

    fn create_group(&mut self, id: &str, kind: &str, name: &str, children: Vec<Item>) {
        let group = Dict::default()
            .with("isa", kind)
            .with("children", children)
            .with("name", quote(name))
            .with("sourceTree", "\"<group>\"");
        self.insert(kind, id, name, group);
    }

    fn find_reference(&self, path: &str) -> Option<String> {
        self.objects("PBXFileReference")
            .find(|(_, file)| unquote(file.text("path")) == path)
            .map(|(id, _)| id.into())
    }

    fn add_reference(&mut self, file: &File) -> String {
        let id = self.new_id();
        self.insert("PBXFileReference", &id, &file.basename, file.reference());
        id
    }

    /// The id of a target's phase, or of the first one with that name when the target has none.
    fn phase_id(&self, kind: &str, name: &str, target: Option<&str>) -> Option<String> {
        let own = target
            .and_then(|t| self.section("PBXNativeTarget")?.dict(t))
            .into_iter()
            .flat_map(|t| t.items("buildPhases"))
            .find(|phase| phase.comment.as_deref() == Some(name))
            .map(|phase| phase.value.text().to_string());
        own.or_else(|| {
            let section = self.section(kind)?;
            section
                .iter()
                .find(|(id, _)| unquote(section.comment(id)) == name)
                .map(|(id, _)| id.into())
        })
    }

    pub fn has_phase(&self, kind: &str, name: &str, target: &str) -> bool {
        self.phase_id(kind, name, Some(target)).is_some()
    }

    /// Adds an empty build phase; copy phases say where they copy to.
    pub fn add_phase(
        &mut self,
        kind: &str,
        name: &str,
        target: &str,
        copies_to: Option<(u8, &str)>,
    ) -> String {
        let id = self.new_id();
        let mut phase = Dict::default()
            .with("isa", kind)
            .with("buildActionMask", "2147483647")
            .with("files", Vec::<Item>::new())
            .with("runOnlyForDeploymentPostprocessing", "0");
        if let Some((folder, path)) = copies_to {
            phase.set("name", quote(name));
            phase.set("dstPath", quote(path));
            phase.set("dstSubfolderSpec", folder.to_string());
        }
        self.insert(kind, &id, name, phase);
        self.target_mut(target)
            .list_mut("buildPhases")
            .push(Item::reference(&id, name));
        id
    }

    fn phase_files(&self, kind: &str, phase: &str) -> &[Item] {
        self.section(kind)
            .and_then(|s| s.dict(phase))
            .map_or(&[], |p| p.items("files"))
    }

    /// Adds a build file for `reference` to a phase, unless the phase already has one.
    fn build(&mut self, file: &File, reference: &str, kind: &str, phase: &str) {
        let known = self.phase_files(kind, phase).iter().any(|item| {
            self.section("PBXBuildFile")
                .and_then(|s| s.dict(item.value.text()))
                .is_some_and(|f| f.text("fileRef") == reference)
        });
        if known {
            return;
        }
        let id = self.new_id();
        let comment = file.comment();
        self.insert("PBXBuildFile", &id, &comment, file.build_file(reference));
        self.section_mut(kind)
            .dict_mut(phase)
            .list_mut("files")
            .push(Item::reference(&id, &comment));
    }

    fn build_in(&mut self, file: &File, reference: &str, kind: &str, name: &str, target: Option<&str>) {
        if let Some(phase) = self.phase_id(kind, name, target) {
            self.build(file, reference, kind, &phase);
        }
    }

    fn add_file(&mut self, path: &str, target: Option<&str>, group: &str, source: bool) {
        let file = File::new(path, &Options::default());
        let reference = match self.find_reference(&file.path) {
            Some(id) => id,
            None => self.add_reference(&file),
        };
        let listed = self
            .group_id(group)
            .is_some_and(|id| self.group_children(&id).iter().any(|i| i.is(&reference)));
        if !listed {
            self.add_to_group(group, &reference, &file.basename);
        }
        let (kind, name) = match source {
            true => ("PBXSourcesBuildPhase", "Sources"),
            false => ("PBXResourcesBuildPhase", "Resources"),
        };
        self.build_in(&file, &reference, kind, name, target);
    }

    pub fn add_resource(&mut self, path: &str, target: Option<&str>, group: &str) {
        self.add_file(path, target, group, false);
    }

    pub fn add_source(&mut self, path: &str, target: Option<&str>, group: &str) {
        self.add_file(path, target, group, true);
    }

    pub fn add_framework(&mut self, path: &str, options: &Options) {
        let linked = File::new(path, &Options { embed: false, ..options.clone() });
        let target = options.target.as_deref();
        let reference = self.find_reference(&linked.path).unwrap_or_else(|| {
            let id = self.add_reference(&linked);
            self.add_to_group("Frameworks", &id, &linked.basename);
            id
        });
        let owner = target.map(String::from).or_else(|| self.first_target());
        let phase = |project: &mut Self, kind: &str, name: &str| {
            project.phase_id(kind, name, target).or_else(|| {
                let copies = (kind == "PBXCopyFilesBuildPhase").then_some((10, ""));
                Some(project.add_phase(kind, name, owner.as_deref()?, copies))
            })
        };
        if !options.no_link
            && let Some(id) = phase(self, "PBXFrameworksBuildPhase", "Frameworks")
        {
            self.build(&linked, &reference, "PBXFrameworksBuildPhase", &id);
        }
        if !options.custom_framework {
            return;
        }
        let dir = path.rsplit_once('/').map_or(".", |(dir, _)| dir);
        let product = self.product_name();
        self.append_setting(&product, "FRAMEWORK_SEARCH_PATHS", search_path(dir));
        if options.embed
            && let Some(id) = phase(self, "PBXCopyFilesBuildPhase", "Embed Frameworks")
        {
            let embedded = File::new(path, options);
            self.build(&embedded, &reference, "PBXCopyFilesBuildPhase", &id);
        }
    }

    fn group_ids(&mut self) -> &mut Map<String, Value> {
        let path = self.source_root().join(GROUP_IDS);
        self.group_ids.get_or_insert_with(|| match fsx::try_json(&path) {
            Some(Value::Object(ids)) => ids,
            _ => Map::new(),
        })
    }

    /// Adds files and folders as a group, replacing the group made from the same path before.
    pub fn add_group(&mut self, files: &[PathBuf], name: &str, path: &Path, options: Group) -> String {
        let entry = json!({"path": path, "name": name});
        let known: Vec<String> = self
            .group_ids()
            .iter()
            .filter(|(_, e)| **e == entry)
            .map(|(id, _)| id.clone())
            .collect();
        for id in known {
            self.remove_group(&id);
            self.group_ids().remove(&id);
        }
        let id = options.id.clone().unwrap_or_else(|| self.new_id());
        self.group_ids().insert(id.clone(), entry);

        let root = self.source_root();
        let mut children = vec![];
        for file_path in files.iter().filter(|f| f.extension().is_none_or(|e| e != "lproj")) {
            let relative = fsx::relative(&root, file_path);
            let file = File::new(&relative.to_string_lossy(), &Options::default());
            if let Some(reference) = self.find_reference(&file_path.to_string_lossy()) {
                children.push(Item::reference(&reference, &file.basename));
                continue;
            }
            if file_path.is_dir() && file.kind != "folder.assetcatalog" {
                let inner: Vec<PathBuf> =
                    fsx::list(file_path).iter().map(|n| file_path.join(n)).collect();
                let options = Group { id: None, in_main: false, target: options.target };
                let id = self.add_group(&inner, &file.basename, file_path, options);
                children.push(Item::reference(&id, &file.basename));
                continue;
            }
            let reference = self.add_reference(&file);
            children.push(Item::reference(&reference, &file.basename));
            if file.is_header() || matches!(file.kind, "text.plist.xml" | "sourcecode.module-map") {
                continue;
            }
            if file.kind == "text.plist.entitlements" {
                let value = quote(&file.path);
                self.set_target_setting(options.target, "CODE_SIGN_ENTITLEMENTS", &value);
            } else if file.is_source() {
                self.build_in(&file, &reference, "PBXSourcesBuildPhase", "Sources", options.target);
            } else if file.group == "Resources" {
                self.build_in(&file, &reference, "PBXResourcesBuildPhase", "Resources", options.target);
            }
        }
        children.extend(self.add_localizations(files, options.target));
        self.create_group(&id, "PBXGroup", name, children);
        if options.in_main {
            self.add_to_main_group(&id, name);
        }
        id
    }

    /// One variant group per file name found in the `.lproj` folders.
    fn add_localizations(&mut self, files: &[PathBuf], target: Option<&str>) -> Vec<Item> {
        let mut variants: Vec<(String, Vec<(String, PathBuf)>)> = vec![];
        for folder in files.iter().filter(|f| f.extension().is_some_and(|e| e == "lproj")) {
            let region = folder.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            self.add_region(&region);
            for name in fsx::list(folder) {
                let stem = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem);
                let localized = (region.clone(), folder.join(&name));
                match variants.iter_mut().find(|(known, _)| known == stem) {
                    Some((_, all)) => all.push(localized),
                    None => variants.push((stem.into(), vec![localized])),
                }
            }
        }
        let root = self.source_root();
        let mut children = vec![];
        for (stem, localized) in variants {
            let storyboard = localized
                .iter()
                .any(|(_, path)| extension(&path.to_string_lossy()) == "storyboard");
            let name = format!("{stem}.{}", if storyboard { "storyboard" } else { "strings" });
            let items = localized
                .into_iter()
                .map(|(region, path)| {
                    let relative = fsx::relative(&root, &path);
                    let options = Options { basename: Some(region.clone()), ..Default::default() };
                    let file = File::new(&relative.to_string_lossy(), &options);
                    Item::reference(&self.add_reference(&file), &region)
                })
                .collect();
            let id = self.new_id();
            self.create_group(&id, "PBXVariantGroup", &name, items);
            let file = File::new(&name, &Options::default());
            self.build_in(&file, &id, "PBXResourcesBuildPhase", "Resources", target);
            children.push(Item::reference(&id, &name));
        }
        children
    }

    fn add_region(&mut self, region: &str) {
        let regions = self.project_mut().list_mut("knownRegions");
        if !regions.iter().any(|i| unquote(i.value.text()) == region) {
            regions.push(Item::text(quote(region)));
        }
    }

    pub fn remove_group(&mut self, id: &str) {
        let mut removed = HashSet::new();
        let mut pending = vec![id.to_string()];
        while let Some(id) = pending.pop() {
            pending.extend(
                self.group_children(&id)
                    .iter()
                    .map(|i| i.value.text().to_string()),
            );
            removed.insert(id);
        }
        self.remove_objects(removed);
    }

    /// Deletes objects along with the build files and list entries that point at them.
    pub fn remove_objects(&mut self, mut removed: HashSet<String>) {
        if removed.is_empty() {
            return;
        }
        for (kind, keys) in [
            ("XCSwiftPackageProductDependency", &["package"][..]),
            ("PBXBuildFile", &["fileRef", "productRef"][..]),
        ] {
            let dependent: Vec<String> = self
                .objects(kind)
                .filter(|(_, o)| keys.iter().any(|k| removed.contains(o.text(k))))
                .map(|(id, _)| id.into())
                .collect();
            removed.extend(dependent);
        }
        for (_, section) in self.root.dict_mut("objects").iter_mut() {
            let Node::Dict(section) = &mut section.value else { continue };
            for id in &removed {
                section.remove(id);
            }
            for (_, object) in section.iter_mut() {
                let Node::Dict(object) = &mut object.value else { continue };
                for (_, property) in object.iter_mut() {
                    if let Node::List(items) = &mut property.value {
                        items.retain(|i| !removed.contains(i.value.text()));
                    }
                }
            }
        }
    }

    /// Removes the files in `dir`, the groups that leaves empty and the search paths into `dirs`.
    pub fn remove_plugin(&mut self, name: &str, dir: &Path, modulemaps: &Path) {
        let root = self.source_root();
        let absolute = |value: &str| {
            let plain = unquote(value).replace('"', "");
            let path = ["$(SRCROOT)", "$(PROJECT_DIR)"]
                .iter()
                .find_map(|prefix| plain.strip_prefix(prefix))
                .map_or(plain.as_str(), |rest| rest.trim_start_matches('/'));
            fsx::resolve(&root, path)
        };
        let mut dirs = vec![dir.to_path_buf()];
        let mut removed = HashSet::new();
        for (id, file) in self.objects("PBXFileReference") {
            let path = absolute(file.text("path"));
            if file.contains("path") && path.starts_with(dir) {
                removed.insert(id.to_string());
                if path.extension().is_some_and(|e| e == "a") {
                    dirs.push(modulemaps.join(path.file_stem().unwrap_or_default()));
                }
            }
        }
        loop {
            let empty: Vec<String> = GROUP_KINDS
                .iter()
                .flat_map(|kind| self.objects(kind).map(move |(id, group)| (*kind, id, group)))
                .filter(|(kind, id, group)| {
                    let children = group.items("children");
                    let candidate = match *kind {
                        "PBXVariantGroup" => !children.is_empty(),
                        _ => unquote(group.text("name")) == name,
                    };
                    candidate
                        && !removed.contains(*id)
                        && children.iter().all(|c| removed.contains(c.value.text()))
                })
                .map(|(_, id, _)| id.to_string())
                .collect();
            if empty.is_empty() {
                break;
            }
            removed.extend(empty);
        }
        self.remove_objects(removed);
        let gone = |value: &str| {
            value.contains(['/', '\\'])
                && dirs.iter().any(|dir| absolute(value).starts_with(dir))
        };
        for (_, config) in self.section_mut("XCBuildConfiguration").iter_mut() {
            let Node::Dict(config) = &mut config.value else { continue };
            let settings = config.dict_mut("buildSettings");
            let mut dropped = vec![];
            for (key, setting) in settings.iter_mut() {
                match &mut setting.value {
                    Node::List(items) => items.retain(|i| !gone(i.value.text())),
                    Node::Text(text) if gone(text) => dropped.push(key.to_string()),
                    _ => {}
                }
            }
            for key in dropped {
                settings.remove(&key);
            }
        }
    }

    /// Id and path of every file directly in a group.
    pub fn group_files(&self, group: &str) -> Vec<(String, String)> {
        let files = self.section("PBXFileReference");
        self.group_children(group)
            .iter()
            .filter_map(|child| {
                let id = child.value.text();
                Some((id.into(), unquote(files?.dict(id)?.text("path"))))
            })
            .collect()
    }

    pub fn add_target(
        &mut self,
        name: &str,
        target_type: &str,
        folder: &Path,
        parent: Option<&str>,
        product: Option<&str>,
    ) -> Result<Target> {
        let product_type_name = product.unwrap_or(target_type);
        let Some(product_type) = product_type(target_type) else {
            anyhow::bail!("Target type invalid: {target_type}");
        };
        let id = self.new_id();
        let mut configurations = vec![];
        for build in ["Debug", "Release"] {
            let mut settings = Dict::default();
            if build == "Debug" {
                let flags = vec![Item::text("\"DEBUG=1\""), Item::text(INHERITED)];
                settings.set("GCC_PREPROCESSOR_DEFINITIONS", flags);
            }
            settings.set("INFOPLIST_FILE", quote(&folder.join("Info.plist").to_string_lossy()));
            settings.set(
                "LD_RUNPATH_SEARCH_PATHS",
                "\"$(inherited) @executable_path/Frameworks @executable_path/../../Frameworks\"",
            );
            settings.set("PRODUCT_NAME", quote(name));
            settings.set("SKIP_INSTALL", "YES");
            let config = self.new_id();
            let object = Dict::default()
                .with("name", build)
                .with("isa", "XCBuildConfiguration")
                .with("buildSettings", settings);
            self.insert("XCBuildConfiguration", &config, build, object);
            configurations.push(Item::reference(&config, build));
        }
        let list = self.new_id();
        let list_name = format!("Build configuration list for PBXNativeTarget \"{name}\"");
        let object = Dict::default()
            .with("isa", "XCConfigurationList")
            .with("buildConfigurations", configurations)
            .with("defaultConfigurationIsVisible", "0")
            .with("defaultConfigurationName", "Release");
        self.insert("XCConfigurationList", &list, &list_name, object);

        let mut file = File::new(
            name,
            &Options {
                explicit_type: Some(product_file_type(product_type_name)),
                ..Default::default()
            },
        );
        file.path = file.basename.clone();
        file.group = "Copy Files";
        let reference = self.add_reference(&file);
        self.add_to_group("Products", &reference, &file.basename);

        let target = Dict::default()
            .with("isa", "PBXNativeTarget")
            .with("name", quote(name))
            .with("productName", quote(name))
            .with_reference("productReference", &reference, &file.basename)
            .with("productType", quote(product_type))
            .with_reference("buildConfigurationList", &list, &list_name)
            .with("buildPhases", Vec::<Item>::new())
            .with("buildRules", Vec::<Item>::new())
            .with("dependencies", Vec::<Item>::new());
        self.insert("PBXNativeTarget", &id, name, target);

        let parent = parent.map(String::from).or_else(|| self.first_target());
        if let Some(parent) = &parent {
            let copy = match product_type_name {
                "watch_app" => Some(("Embed Watch Content", 16, "$(CONTENTS_FOLDER_PATH)/Watch")),
                "app_extension" | "watch_extension" => Some(("Copy Files", 13, "")),
                _ => None,
            };
            if let Some((name, folder, path)) = copy {
                let phase =
                    self.add_phase("PBXCopyFilesBuildPhase", name, parent, Some((folder, path)));
                self.build(&file, &reference, "PBXCopyFilesBuildPhase", &phase);
            }
        }
        self.project_mut().list_mut("targets").push(Item::reference(&id, name));
        if let Some(parent) = parent {
            self.add_dependency(&parent, &id);
        }
        Ok(Target {
            id,
            name: name.into(),
            product_type: product_type.into(),
        })
    }

    pub fn add_dependency(&mut self, target: &str, on: &str) {
        let name = self
            .section("PBXNativeTarget")
            .and_then(|s| s.dict(on))
            .map_or(String::new(), |t| unquote(t.text("name")));
        let (dependency, proxy) = (self.new_id(), self.new_id());
        let project = self.project_id();
        let object = Dict::default()
            .with("isa", "PBXContainerItemProxy")
            .with_reference("containerPortal", &project, "Project object")
            .with("proxyType", "1")
            .with("remoteGlobalIDString", on)
            .with("remoteInfo", quote(&name));
        self.insert("PBXContainerItemProxy", &proxy, "PBXContainerItemProxy", object);
        let object = Dict::default()
            .with("isa", "PBXTargetDependency")
            .with_reference("target", on, &name)
            .with_reference("targetProxy", &proxy, "PBXContainerItemProxy");
        self.insert("PBXTargetDependency", &dependency, "PBXTargetDependency", object);
        self.target_mut(target)
            .list_mut("dependencies")
            .push(Item::reference(&dependency, "PBXTargetDependency"));
    }

    pub fn remove_targets(&mut self, product_type: &str) {
        for target in self.targets() {
            if target.product_type == product_type {
                self.remove_target(&target);
            }
        }
    }

    fn remove_target(&mut self, target: &Target) {
        let Some(object) = self.section("PBXNativeTarget").and_then(|s| s.dict(&target.id)) else {
            return;
        };
        let ids = |items: &[Item]| -> Vec<String> {
            items.iter().map(|i| i.value.text().to_string()).collect()
        };
        let phases = ids(object.items("buildPhases"));
        let product = object.text("productReference").to_string();
        let list = object.text("buildConfigurationList").to_string();
        let mut removed: HashSet<String> = [target.id.clone(), product.clone(), list].into();
        removed.extend(self.target_configurations(&target.id));
        for (_, section) in self.root.dict("objects").into_iter().flat_map(Dict::iter) {
            for (id, object) in section.value.dict().into_iter().flat_map(Dict::dicts) {
                if phases.iter().any(|p| p == id) {
                    removed.extend(ids(object.items("files")));
                }
            }
        }
        removed.extend(phases);

        let used = |id: &str, removed: &HashSet<String>| {
            self.objects("PBXBuildFile")
                .any(|(file, o)| o.text("fileRef") == id && !removed.contains(file))
        };
        let frameworks: Vec<String> = self
            .group_id("Frameworks")
            .map_or(vec![], |id| ids(self.group_children(&id)))
            .into_iter()
            .filter(|id| {
                self.objects("PBXBuildFile")
                    .any(|(file, o)| o.text("fileRef") == *id && removed.contains(file))
                    && !used(id, &removed)
            })
            .collect();
        removed.extend(frameworks);

        for (id, dependency) in self.objects("PBXTargetDependency") {
            if dependency.text("target") == target.id {
                removed.insert(id.into());
                removed.insert(dependency.text("targetProxy").into());
            }
        }
        let is_product = |item: &Item| {
            self.section("PBXBuildFile")
                .and_then(|s| s.dict(item.value.text()))
                .is_some_and(|f| f.text("fileRef") == product)
        };
        let emptied: Vec<String> = self
            .objects("PBXCopyFilesBuildPhase")
            .filter(|(_, phase)| {
                let files = phase.items("files");
                !files.is_empty() && files.iter().all(is_product)
            })
            .map(|(id, _)| id.into())
            .collect();
        removed.extend(emptied);
        self.remove_objects(removed);
        self.project_mut()
            .dict_mut("attributes")
            .dict_mut("TargetAttributes")
            .remove(&target.id);
        if let Some(group) = self.find_group(&target.name) {
            self.remove_group(&group);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ManualSigning {
    pub team: Option<String>,
    pub uuid: Option<String>,
    pub name: Option<String>,
    pub identity: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Signing {
    Automatic { team: Option<String> },
    Manual(Vec<ManualSigning>),
}

const IDENTITY: &str = "\"CODE_SIGN_IDENTITY[sdk=iphoneos*]\"";

fn patch(dict: &mut Dict, key: &str, value: Option<&str>) {
    match value {
        Some(value) => dict.set(key, quote(value)),
        None => drop(dict.remove(key)),
    }
}

impl XcodeProject {
    pub fn signing(&self, target: &str) -> Option<Signing> {
        let target = self.target(target)?.id;
        let attributes = self
            .project()?
            .dict("attributes")?
            .dict("TargetAttributes")?
            .dict(&target)?;
        let text = |dict: &Dict, key: &str| dict.get(key).map(|n| unquote(n.text()));
        match text(attributes, "ProvisioningStyle")?.as_str() {
            "Automatic" => Some(Signing::Automatic {
                team: text(attributes, "DevelopmentTeam"),
            }),
            "Manual" => Some(Signing::Manual(
                self.target_configurations(&target)
                    .iter()
                    .filter_map(|id| self.configuration(id))
                    .map(|(_, settings)| ManualSigning {
                        team: text(settings, "DEVELOPMENT_TEAM"),
                        uuid: text(settings, "PROVISIONING_PROFILE"),
                        name: text(settings, "PROVISIONING_PROFILE_SPECIFIER"),
                        identity: text(settings, IDENTITY),
                    })
                    .collect(),
            )),
            _ => None,
        }
    }

    fn sign(&mut self, target: &str, style: &str, signing: &ManualSigning) {
        let attributes = self
            .project_mut()
            .dict_mut("attributes")
            .dict_mut("TargetAttributes")
            .dict_mut(target);
        patch(attributes, "DevelopmentTeam", signing.team.as_deref());
        attributes.set("ProvisioningStyle", style);
        for id in self.target_configurations(target) {
            let settings = self.settings_mut(&id);
            for (key, value) in [
                (IDENTITY, &signing.identity),
                ("DEVELOPMENT_TEAM", &signing.team),
                ("PROVISIONING_PROFILE", &signing.uuid),
                ("PROVISIONING_PROFILE_SPECIFIER", &signing.name),
            ] {
                patch(settings, key, value.as_deref());
            }
        }
    }

    pub fn sign_automatically(&mut self, target: &str, team: Option<&str>) {
        let signing = ManualSigning {
            team: team.map(String::from),
            identity: Some("iPhone Developer".into()),
            ..Default::default()
        };
        self.sign(target, "Automatic", &signing);
    }

    pub fn sign_manually(&mut self, target: &str, signing: &ManualSigning) {
        self.sign(target, "Manual", signing);
    }

    /// Manual signing for a target by name, with the identity set for the whole project too.
    pub fn sign_app_manually(&mut self, name: &str, signing: &ManualSigning) {
        let Some(target) = self.target(name) else { return };
        for id in self.project_configurations() {
            patch(self.settings_mut(&id), IDENTITY, signing.identity.as_deref());
        }
        self.sign_manually(&target.id, signing);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A small app project with one target, on disk.
    pub fn sample(dir: &Path) -> XcodeProject {
        let path = dir.join("platforms/ios/app.xcodeproj/project.pbxproj");
        let text = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objects = {
		F1 /* Frameworks */ = {isa = PBXFrameworksBuildPhase; files = (); };
		G1 = {isa = PBXGroup; children = (G2 /* Resources */, G3 /* Frameworks */, G4 /* Products */, ); };
		G2 /* Resources */ = {isa = PBXGroup; children = (); name = Resources; };
		G3 /* Frameworks */ = {isa = PBXGroup; children = (); name = Frameworks; };
		G4 /* Products */ = {isa = PBXGroup; children = (); name = Products; };
		T1 /* app */ = {isa = PBXNativeTarget; buildConfigurationList = L1; buildPhases = (S1 /* Sources */, F1 /* Frameworks */, R1 /* Resources */, ); dependencies = (); name = app; productType = "com.apple.product-type.application"; };
		P1 /* Project object */ = {isa = PBXProject; attributes = {TargetAttributes = {T1 = {ProvisioningStyle = Automatic; }; }; }; buildConfigurationList = L2; mainGroup = G1; targets = (T1 /* app */, ); };
		R1 /* Resources */ = {isa = PBXResourcesBuildPhase; files = (); };
		S1 /* Sources */ = {isa = PBXSourcesBuildPhase; files = (); };
		C1 /* Debug */ = {isa = XCBuildConfiguration; buildSettings = {PRODUCT_NAME = app; }; name = Debug; };
		C2 /* Release */ = {isa = XCBuildConfiguration; buildSettings = {PRODUCT_NAME = app; HEADER_SEARCH_PATHS = x; }; name = Release; };
		C3 /* Debug */ = {isa = XCBuildConfiguration; buildSettings = {}; name = Debug; };
		L1 = {isa = XCConfigurationList; buildConfigurations = (C1 /* Debug */, C2 /* Release */, ); };
		L2 = {isa = XCConfigurationList; buildConfigurations = (C3 /* Debug */, ); };
	};
	rootObject = P1 /* Project object */;
}
"#;
        fsx::write(&path, text).unwrap();
        XcodeProject::open(&path).unwrap()
    }

    fn text(project: &XcodeProject) -> String {
        pbx::print(&project.root)
    }

    #[test]
    fn groups_replace_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        let source = dir.path().join("src");
        for file in ["A.swift", "A.h", "sub/B.m", "en.lproj/Info.strings", "x.json"] {
            fsx::write(&source.join(file), "").unwrap();
        }
        let files: Vec<PathBuf> = fsx::list(&source).iter().map(|n| source.join(n)).collect();
        let options = || Group { in_main: true, target: Some("T1"), ..Default::default() };
        project.add_group(&files, "code", &source, options());
        let first = text(&project).lines().count();
        project.add_group(&files, "code", &source, options());
        let written = text(&project);
        assert_eq!(written.lines().count(), first, "{written}");
        assert_eq!(written.matches("A.swift in Sources").count(), 2);
        assert_eq!(written.matches("path = ../../src/sub/B.m").count(), 1);
        assert_eq!(written.matches("Info.strings in Resources").count(), 2);
        assert!(!written.contains("A.h in"));
    }

    #[test]
    fn frameworks_link_and_embed_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        let options = Options {
            custom_framework: true,
            embed: true,
            sign: true,
            ..Default::default()
        };
        for _ in 0..2 {
            project.add_framework("../../lib/My Kit.xcframework", &options);
        }
        let written = text(&project);
        assert_eq!(written.matches("My Kit.xcframework in Frameworks").count(), 2);
        assert_eq!(written.matches("My Kit.xcframework in Embed Frameworks").count(), 2);
        assert!(written.contains("ATTRIBUTES = (CodeSignOnCopy, )"));
        assert!(written.contains(r#""\"../../lib\"""#));
    }

    #[test]
    fn targets_come_and_go_without_a_trace() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        let before = text(&project);
        let target = project
            .add_target("widget", "app_extension", Path::new("../ext/widget"), None, None)
            .unwrap();
        for (kind, name) in [
            ("PBXSourcesBuildPhase", "Sources"),
            ("PBXFrameworksBuildPhase", "Frameworks"),
        ] {
            project.add_phase(kind, name, &target.id, None);
        }
        let options = Options { target: Some(target.id.clone()), ..Default::default() };
        project.add_framework("WidgetKit.framework", &options);
        assert!(text(&project).contains("System/Library/Frameworks/WidgetKit.framework"));
        project.sign_automatically(&target.id, Some("TEAM"));
        project.remove_targets(APP_EXTENSION);
        assert_eq!(text(&project), before);
    }

    #[test]
    fn signing_is_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        assert_eq!(project.signing("app"), Some(Signing::Automatic { team: None }));
        let manual = ManualSigning {
            team: Some("T E".into()),
            uuid: Some("1-2".into()),
            name: Some("My Profile".into()),
            identity: Some("iPhone Distribution".into()),
        };
        project.sign_app_manually("app", &manual);
        assert_eq!(project.signing("app"), Some(Signing::Manual(vec![manual.clone(), manual])));
        project.sign_automatically("T1", Some("X"));
        assert_eq!(project.signing("app"), Some(Signing::Automatic { team: Some("X".into()) }));
    }

    #[test]
    fn plugins_leave_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        let before = text(&project);
        let plugin = dir.path().join("plug/platforms/ios");
        fsx::write(&plugin.join("src/P.m"), "").unwrap();
        let files = [plugin.join("src/P.m")];
        let group = Group { in_main: true, target: Some("T1"), ..Default::default() };
        project.add_group(&files, "plug", &plugin.join("src"), group);
        project.add_header_search_path(&plugin.join("src"), None);
        project.add_framework("../../plug/platforms/ios/P.framework", &Options {
            custom_framework: true,
            ..Default::default()
        });
        project.remove_plugin("plug", &plugin, &dir.path().join(".plugins"));
        let written = text(&project);
        assert!(!written.contains("P.m") && !written.contains("plug"), "{written}");
        assert!(written.lines().count() < before.lines().count() + 12);
    }
}
