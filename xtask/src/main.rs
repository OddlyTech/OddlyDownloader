//! Generates reviewable files only; never installs extensions or host entries.

mod update_manifest;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand, ValueEnum};
use fluent_bundle::{FluentBundle, FluentResource};
use serde_json::{Value, json};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign a local update plan and packages without publishing or installing anything.
    SignUpdate {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        package_dir: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Build unpacked Chromium and Firefox P0 probes, without a Node build chain.
    ExtensionProbe,
    /// Write a native host manifest. Registration remains a separate manual step.
    NativeManifest {
        #[arg(long, value_enum)]
        browser: Browser,
        #[arg(long)]
        host: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Browser {
    Chromium,
    Firefox,
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::SignUpdate {
            plan,
            key_file,
            package_dir,
            out,
        } => {
            update_manifest::sign(&plan, &key_file, &package_dir, &out)?;
            println!("Signed update manifest written.");
        }
        Command::ExtensionProbe => {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .context("workspace root")?;
            let output = root.join("dist/p0-extension");
            build_extension(root, &output)?;
            println!("{}", output.display());
        }
        Command::NativeManifest { browser, host, out } => {
            let host = std::fs::canonicalize(host).context("native host binary must exist")?;
            let text = serde_json::to_vec_pretty(&host_manifest(browser, &host))?;
            std::fs::write(out, text)?;
        }
    }
    Ok(())
}

fn manifest(browser: Browser) -> Value {
    let identity = od_nmhost::probe_identity();
    let mut manifest = json!({
        "manifest_version": 3, "name": "__MSG_extensionName__", "version": "0.1.0",
        "description": "__MSG_extensionDescription__", "default_locale": "en",
        "permissions": ["nativeMessaging", "storage"],
        "action": {"default_title":"__MSG_extensionName__"},
        "content_security_policy": {"extension_pages":"script-src 'self'; object-src 'none'; connect-src 'self'"}
    });
    match browser {
        Browser::Chromium => {
            manifest["background"] = json!({"service_worker":"worker.js","type":"module"});
            manifest["minimum_chrome_version"] = "128".into();
            manifest["key"] = identity.chromium_key.into();
        }
        Browser::Firefox => {
            // Firefox MV3 uses event pages; it does not implement service workers.
            manifest["background"] = json!({"scripts":["worker.js"],"type":"module"});
            manifest["browser_specific_settings"] = json!({"gecko":{
                "id":identity.firefox_id, "strict_min_version":"128.0",
                "data_collection_permissions":{"required":["none"]}
            }});
        }
    }
    manifest
}

fn host_manifest(browser: Browser, host: &Path) -> Value {
    let identity = od_nmhost::probe_identity();
    let mut manifest = json!({"name":od_nmhost::HOST_NAME,"description":"OddlyDownloader P0 connection probe","path":host,"type":"stdio"});
    match browser {
        Browser::Chromium => {
            manifest["allowed_origins"] =
                json!([format!("chrome-extension://{}/", identity.chromium_id)])
        }
        Browser::Firefox => manifest["allowed_extensions"] = json!([identity.firefox_id]),
    }
    manifest
}

fn compile_locale(path: &Path, language: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let source = std::fs::read_to_string(path)?;
    let resource =
        FluentResource::try_new(source).map_err(|_| anyhow::anyhow!("invalid Fluent resource"))?;
    let keys: Vec<_> = resource
        .entries()
        .filter_map(|entry| match entry {
            fluent_syntax::ast::Entry::Message(message) => Some(message.id.name.to_owned()),
            _ => None,
        })
        .collect();
    let mut bundle = FluentBundle::new(vec![language.parse()?]);
    bundle.set_use_isolating(false);
    bundle
        .add_resource(resource)
        .map_err(|_| anyhow::anyhow!("duplicate Fluent message"))?;
    let mut strings = BTreeMap::new();
    for key in keys {
        let pattern = bundle
            .get_message(&key)
            .and_then(|message| message.value())
            .context("missing Fluent value")?;
        let mut errors = Vec::new();
        let value = bundle
            .format_pattern(pattern, None, &mut errors)
            .into_owned();
        if !errors.is_empty() {
            bail!("P0 extension labels must format without runtime arguments: {key}");
        }
        strings.insert(key, value);
    }
    Ok(strings)
}

fn build_extension(root: &Path, output: &Path) -> anyhow::Result<()> {
    let mut locales = BTreeMap::new();
    for language in ["en-US", "zh-CN", "zh-TW", "ja-JP"] {
        locales.insert(
            language,
            compile_locale(
                &root.join(format!("extension/locales/{language}.ftl")),
                language,
            )?,
        );
    }
    let expected: Vec<_> = locales["en-US"].keys().collect();
    for labels in locales.values() {
        if labels.keys().collect::<Vec<_>>() != expected {
            bail!("extension translation keys differ");
        }
    }
    for (name, browser) in [
        ("chromium", Browser::Chromium),
        ("firefox", Browser::Firefox),
    ] {
        let directory = output.join(name);
        std::fs::create_dir_all(&directory)?;
        for file in [
            "worker.js",
            "protocol.js",
            "probe.js",
            "probe.html",
            "probe.css",
        ] {
            std::fs::copy(root.join("extension/src").join(file), directory.join(file))?;
        }
        std::fs::write(
            directory.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest(browser))?,
        )?;
        std::fs::write(
            directory.join("strings.json"),
            serde_json::to_vec(&locales)?,
        )?;
        for (language, chromium_tag) in [
            ("en-US", "en"),
            ("zh-CN", "zh_CN"),
            ("zh-TW", "zh_TW"),
            ("ja-JP", "ja"),
        ] {
            let directory = directory.join("_locales").join(chromium_tag);
            std::fs::create_dir_all(&directory)?;
            let labels = &locales[language];
            let messages = json!({
                "extensionName":{"message":labels["extension-name"]},
                "extensionDescription":{"message":labels["extension-description"]},
                "loadError":{"message":labels["status-load-error"]}
            });
            std::fs::write(
                directory.join("messages.json"),
                serde_json::to_vec_pretty(&messages)?,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_use_only_probe_permissions_and_registered_origins() {
        for browser in [Browser::Chromium, Browser::Firefox] {
            let extension = manifest(browser);
            assert_eq!(extension["manifest_version"], 3);
            assert_eq!(
                extension["permissions"],
                json!(["nativeMessaging", "storage"])
            );
            assert!(extension.get("host_permissions").is_none());
            let host = host_manifest(browser, Path::new("od-nmhost"));
            assert_eq!(host["name"], od_nmhost::HOST_NAME);
            assert_eq!(host["type"], "stdio");
            match browser {
                Browser::Chromium => assert!(
                    host["allowed_origins"][0]
                        .as_str()
                        .unwrap()
                        .starts_with("chrome-extension://")
                ),
                Browser::Firefox => assert_eq!(
                    host["allowed_extensions"][0],
                    od_nmhost::probe_identity().firefox_id
                ),
            }
        }
    }

    #[test]
    fn generated_artifacts_have_all_entry_points_and_translations() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let output = tempfile::tempdir().unwrap();
        build_extension(root, output.path()).unwrap();
        for browser in ["chromium", "firefox"] {
            for file in [
                "manifest.json",
                "worker.js",
                "protocol.js",
                "probe.js",
                "probe.html",
                "probe.css",
                "strings.json",
                "_locales/en/messages.json",
            ] {
                assert!(
                    output.path().join(browser).join(file).is_file(),
                    "{browser}/{file}"
                );
            }
        }
    }
}
