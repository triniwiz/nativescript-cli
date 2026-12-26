use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, Rgba, RgbaImage, imageops};
use rayon::prelude::*;
use serde_json::{Value, json};

use crate::fsx;
use crate::project::Project;
use crate::ui;

const DEFAULT_OVERLAY_SCALE: f64 = 0.8;

fn definitions() -> Value {
    serde_json::from_str(include_str!("../assets/image-definitions.json"))
        .expect("the bundled definitions are valid")
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Icons,
    Splashes,
}

pub struct Request<'a> {
    pub image: &'a Path,
    pub background: Option<&'a str>,
    pub platform: Option<&'a str>,
}

fn ios_group(dir: &Path, definitions: &Value) -> Vec<Value> {
    let Some(contents) = fsx::try_json(&dir.join("Contents.json")) else {
        return vec![];
    };
    let folder = dir.file_name().unwrap_or_default();
    let known = |file: &Value| {
        definitions
            .as_object()
            .into_iter()
            .flat_map(|groups| groups.values())
            .filter_map(Value::as_array)
            .flatten()
            .find(|item| {
                item["filename"] == *file
                    && item["directory"]
                        .as_str()
                        .is_some_and(|d| Path::new(d).file_name() == Some(folder))
            })
    };
    let mut found = vec![];
    for image in contents["images"].as_array().into_iter().flatten() {
        let mut image = image.clone();
        let Some(file) = image["filename"].as_str().map(String::from) else {
            continue;
        };
        image["path"] = json!(dir.join(&file));
        let size = image["size"].as_str().and_then(|size| {
            let (width, height) = size.split_once('x')?;
            Some((width.parse::<f64>().ok()?, height.parse::<f64>().ok()?))
        });
        if let Some((width, height)) = size {
            image["width"] = json!(width);
            image["height"] = json!(height);
        }
        if let Some(known) = known(&image["filename"]) {
            for key in ["width", "height", "resizeOperation", "overlayImageScale", "scale"] {
                if image[key].is_null() {
                    image[key] = known[key].clone();
                }
            }
            image["rgba"] = known["rgba"].clone();
        } else if size.is_none() {
            ui::warn(format!(
                "Didn't find a matching image definition for file {}. This file will be skipped from resources generation.",
                Path::new(folder).join(&file).display()
            ));
            continue;
        }
        found.push(image);
    }
    found
}

fn ios(project: &Project, kind: Kind) -> Vec<Value> {
    let base = project.resources_dir().join("iOS/Assets.xcassets");
    let dirs: &[&str] = match kind {
        Kind::Icons => &["AppIcon.appiconset"],
        Kind::Splashes => &[
            "LaunchScreen.AspectFill.imageset",
            "LaunchScreen.Center.imageset",
            "LaunchImage.launchimage",
        ],
    };
    let definitions = &definitions()["ios"];
    dirs.iter()
        .flat_map(|dir| ios_group(&base.join(dir), definitions))
        .collect()
}

fn android(project: &Project, kind: Kind) -> Vec<Value> {
    let dir = project.resources_dir().join("Android");
    let base = if project.android_resources_migrated() {
        dir.join("src/main/res")
    } else {
        dir
    };
    let legacy = std::fs::read_to_string(fsx::resolve(&base, "../AndroidManifest.xml"))
        .is_ok_and(|text| !text.contains("android:icon=\"@mipmap/ic_launcher\""));
    let definitions = &definitions()[if legacy { "android_legacy" } else { "android" }];
    let groups: &[&str] = match kind {
        Kind::Icons => &["icons"],
        Kind::Splashes => &["splashBackgrounds", "splashCenterImages"],
    };
    groups
        .iter()
        .filter_map(|group| definitions[group].as_array())
        .flatten()
        .map(|item| {
            let mut item = item.clone();
            item["path"] = json!(
                base.join(item["directory"].as_str().unwrap_or_default())
                    .join(item["filename"].as_str().unwrap_or_default())
            );
            item
        })
        .collect()
}

fn color(text: &str) -> Result<Rgba<u8>> {
    csscolorparser::parse(text)
        .map(|c| Rgba(c.to_rgba8()))
        .map_err(|_| anyhow!("Unable to parse color from string: {text}"))
}

fn scale_to_fit(source: &DynamicImage, width: f64, height: f64) -> Result<RgbaImage> {
    let (w, h) = (f64::from(source.width()), f64::from(source.height()));
    let ratio = (width / w).min(height / h);
    let pixels = |side: f64| ((side * ratio).round() as u32).max(1);
    let mut target = DynamicImage::new(pixels(w), pixels(h), source.color());
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    Resizer::new().resize(source, &mut target, &options)?;
    Ok(target.into_rgba8())
}

fn on_background(background: Rgba<u8>, width: f64, height: f64, overlay: Option<&RgbaImage>) -> RgbaImage {
    let mut canvas = RgbaImage::from_pixel(width.round() as u32, height.round() as u32, background);
    if let Some(overlay) = overlay {
        let centered = |outer: u32, inner: u32| (i64::from(outer) - i64::from(inner) + 1).div_euclid(2);
        let left = centered(canvas.width(), overlay.width());
        let top = centered(canvas.height(), overlay.height());
        imageops::overlay(&mut canvas, overlay, left, top);
    }
    canvas
}

fn write_color(item: &Value, path: &Path, request: &Request) -> Result<()> {
    let Some(name) = item["data"]["colorName"].as_str() else {
        return Ok(());
    };
    let given = match item["data"]["fromKey"].as_str() {
        Some("background") => request.background,
        _ => None,
    };
    let text = given
        .or_else(|| item["data"]["default"].as_str())
        .unwrap_or("white");
    match color(text) {
        Ok(Rgba([r, g, b, _])) => fsx::write(
            path,
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<resources>\n    <color name=\"{name}\">#{r:02X}{g:02X}{b:02X}</color>\n</resources>"
            ),
        ),
        Err(_) => {
            ui::info(format!(
                "Failed to write provided color to {} -> {name}. See --log trace for more info.",
                path.display()
            ));
            Ok(())
        }
    }
}

fn generate_one(item: &Value, source: &DynamicImage, request: &Request) -> Result<()> {
    let path = PathBuf::from(item["path"].as_str().context("an image path")?);
    match item["operation"].as_str() {
        Some("delete") => return fsx::remove(&path),
        Some("writeXMLColor") => return write_color(item, &path, request),
        _ => {}
    }
    let scale = item["scale"]
        .as_f64()
        .or_else(|| item["scale"].as_str()?.split('x').next()?.parse().ok())
        .filter(|s| *s > 0.0)
        .unwrap_or(1.0);
    let side = |key: &str| item[key].as_f64().unwrap_or_default();
    let (width, height) = (side("width") * scale, side("height") * scale);
    if width <= 0.0 || height <= 0.0 {
        ui::warn(format!(
            "Image {} is skipped as its width and height are invalid.",
            item["filename"].as_str().unwrap_or_default()
        ));
        return Ok(());
    }
    let background = || color(request.background.unwrap_or("white"));
    let mut image = match item["resizeOperation"].as_str().unwrap_or("resize") {
        "overlayWith" => {
            let factor = item["overlayImageScale"].as_f64().unwrap_or(DEFAULT_OVERLAY_SCALE);
            let side = (width.min(height) * factor).round();
            let overlay = scale_to_fit(source, side, side)?;
            on_background(background()?, width, height, Some(&overlay))
        }
        "blank" => on_background(background()?, width, height, None),
        "resize" => scale_to_fit(source, width, height)?,
        "outerScale" => {
            let inner = scale_to_fit(source, side("width"), side("height"))?;
            on_background(Rgba([0; 4]), width, height, Some(&inner))
        }
        other => bail!("Invalid image generation operation: {other}"),
    };
    if item["rgba"] == false {
        let (width, height) = (f64::from(image.width()), f64::from(image.height()));
        image = on_background(Rgba([255; 4]), width, height, Some(&image));
    }
    fsx::ensure_dir(path.parent().unwrap_or(Path::new(".")))?;
    let opaque = matches!(path.extension().and_then(|e| e.to_str()), Some("jpg" | "jpeg"));
    let image = DynamicImage::from(image);
    let result = if opaque || item["rgba"] == false {
        image.into_rgb8().save(&path)
    } else {
        image.save(&path)
    };
    result.with_context(|| format!("Unable to write {}", path.display()))
}

pub fn generate(project: &Project, kind: Kind, request: &Request) -> Result<()> {
    let name = match kind {
        Kind::Icons => ["icons", "Icons"],
        Kind::Splashes => ["splash screens", "Splash screens"],
    };
    ui::info(format!("Generating {} ...", name[0]));
    let wants = |platform: &str| {
        request
            .platform
            .is_none_or(|p| p.eq_ignore_ascii_case(platform))
    };
    let mut items = vec![];
    if wants("ios") {
        items.extend(ios(project, kind));
    }
    if wants("android") {
        items.extend(android(project, kind));
    }
    let source = image::open(request.image)
        .with_context(|| format!("Unable to read the image {}", request.image.display()))?
        .into_rgba8();
    let source = DynamicImage::from(source);
    let (deletions, rest): (Vec<Value>, Vec<Value>) =
        items.into_iter().partition(|i| i["operation"] == "delete");
    for item in &deletions {
        generate_one(item, &source, request)?;
    }
    rest.par_iter()
        .try_for_each(|item| generate_one(item, &source, request))?;
    ui::info(format!("{} generation completed.", name[1]));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::tests::sample;

    #[test]
    fn icons_are_generated_for_both_platforms() {
        let (root, project) = sample(json!({}), "export default { id: 'a.b' }");
        let icons = project
            .resources_dir()
            .join("iOS/Assets.xcassets/AppIcon.appiconset");
        fsx::write_json(
            &icons.join("Contents.json"),
            &json!({"images": [
                {"size": "20x20", "filename": "icon-20@2x.png", "scale": "2x"},
                {"idiom": "iphone"},
            ]}),
        )
        .unwrap();
        fsx::ensure_dir(&project.resources_dir().join("Android/src/main/res")).unwrap();
        let source = root.path().join("logo.png");
        RgbaImage::from_pixel(200, 100, Rgba([255, 0, 0, 255])).save(&source).unwrap();
        let request = Request {
            image: &source,
            background: None,
            platform: None,
        };
        generate(&project, Kind::Icons, &request).unwrap();
        let icon = image::open(icons.join("icon-20@2x.png")).unwrap();
        assert_eq!((icon.width(), icon.height()), (40, 20));
        let android = fsx::files(&project.resources_dir().join("Android"));
        assert!(android.iter().any(|f| f.ends_with("mipmap-xxxhdpi/ic_launcher.png")), "{android:?}");
    }

    #[test]
    fn overlays_are_centered_on_the_background() {
        let red = RgbaImage::from_pixel(2, 2, Rgba([255, 0, 0, 255]));
        let image = on_background(color("#00f").unwrap(), 6.0, 6.0, Some(&red));
        assert_eq!(image.get_pixel(0, 0), &Rgba([0, 0, 255, 255]));
        assert_eq!(image.get_pixel(2, 3), &Rgba([255, 0, 0, 255]));
        assert_eq!(image.get_pixel(4, 4), &Rgba([0, 0, 255, 255]));
    }
}
