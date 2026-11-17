//! Read the environment groups ("Minimal Install", "Server with GUI", ...) from the comps
//! metadata of the package repositories on an Anaconda installation image.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::image::{FileSystem, Image};

/// Repositories that can carry comps metadata, RHEL 8 and newer split them into BaseOS and
/// AppStream, which have to be merged as environments can refer to groups of both.
const REPOSITORIES: &[&str] = &["", "BaseOS", "AppStream"];

const MAX_REPOMD_SIZE: u64 = 1024 * 1024;
const MAX_COMPS_SIZE: u64 = 64 * 1024 * 1024;

/// Packages that make an environment boot into a graphical session.
const GRAPHICAL_PACKAGES: &[&str] = &["gdm", "lightdm", "sddm", "lxdm"];
const GRAPHICAL_PREFIX: &str = "xorg-x11-";
const GRAPHICAL_GROUP: &str = "x11";

const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

#[derive(Debug, Serialize)]
pub struct Environment {
    pub id: String,
    pub name: String,
    /// translated names by locale, e.g. zh_CN
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<String, String>,
    /// installs a graphical session
    pub graphical: bool,
}

#[derive(Default)]
struct ParsedEnvironment {
    name: String,
    names: BTreeMap<String, String>,
    order: Option<u32>,
    groups: Vec<String>,
}

#[derive(Default)]
struct Comps {
    environments: Vec<(String, ParsedEnvironment)>,
    /// mandatory and default packages of each group
    groups: HashMap<String, HashSet<String>>,
}

/// The environment groups of the image, sorted like the installer shows them.
pub fn read_environments(image: &Image, fs: &dyn FileSystem) -> Result<Vec<Environment>> {
    let mut comps = Comps::default();
    for repo in REPOSITORIES {
        // comps metadata is optional, the image might still be usable
        if let Err(err) = read_repository(image, fs, repo, &mut comps) {
            eprintln!("warning: reading comps of repository '{repo}' failed: {err:#}");
        }
    }

    let mut seen = HashSet::new();
    let mut environments: Vec<_> =
        comps.environments.into_iter().filter(|(id, _)| seen.insert(id.clone())).collect();
    environments.sort_by(|(a_id, a), (b_id, b)| {
        (a.order.unwrap_or(u32::MAX), a_id).cmp(&(b.order.unwrap_or(u32::MAX), b_id))
    });

    Ok(environments
        .into_iter()
        .map(|(id, env)| {
            let graphical = env.groups.iter().any(|group| {
                group == GRAPHICAL_GROUP
                    || comps.groups.get(group).is_some_and(|packages| {
                        packages.iter().any(|p| {
                            p.starts_with(GRAPHICAL_PREFIX) || GRAPHICAL_PACKAGES.contains(&p.as_str())
                        })
                    })
            });
            Environment { id, name: env.name, names: env.names, graphical }
        })
        .collect())
}

fn read_repository(image: &Image, fs: &dyn FileSystem, repo: &str, comps: &mut Comps) -> Result<()> {
    let repomd_path = format!("{repo}/repodata/repomd.xml");
    let Some(entry) = fs.lookup(image, &repomd_path)? else {
        return Ok(());
    };
    if entry.is_dir || entry.size > MAX_REPOMD_SIZE {
        return Ok(());
    }
    let data = entry.read_all(image, MAX_REPOMD_SIZE)?;
    let text = String::from_utf8_lossy(&data);
    let Some(href) = comps_location(&text).context("parsing repomd.xml failed")? else {
        return Ok(());
    };

    let path = format!("{repo}/{href}");
    let Some(entry) = fs.lookup(image, &path)? else {
        bail!("'{path}' not found");
    };
    if entry.is_dir || entry.size > MAX_COMPS_SIZE {
        bail!("'{path}' is not a regular file or too large");
    }
    let data = decompress(entry.read_all(image, MAX_COMPS_SIZE)?)
        .with_context(|| format!("decompressing '{path}' failed"))?;
    parse_comps(&String::from_utf8_lossy(&data), comps).with_context(|| format!("parsing '{path}' failed"))
}

/// Location of the comps file in repomd.xml, the uncompressed variant is preferred.
fn comps_location(repomd: &str) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(repomd)?;
    let mut locations = HashMap::new();
    for data in doc.root_element().children().filter(|n| n.has_tag_name("data")) {
        let Some(kind) = data.attribute("type").filter(|t| t.starts_with("group")) else {
            continue;
        };
        if let Some(href) =
            data.children().find(|n| n.has_tag_name("location")).and_then(|n| n.attribute("href"))
        {
            locations.insert(kind.to_string(), href.to_string());
        }
    }
    let preferred = ["group", "group_gz", "group_zst"];
    Ok(preferred.iter().find_map(|kind| locations.remove(*kind)).or_else(|| locations.into_values().next()))
}

fn decompress(data: Vec<u8>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if data.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        ruzstd::decoding::StreamingDecoder::new(data.as_slice())?
            .take(MAX_COMPS_SIZE)
            .read_to_end(&mut out)?;
    } else if data.starts_with(&[0x1f, 0x8b]) {
        flate2::read::GzDecoder::new(data.as_slice()).take(MAX_COMPS_SIZE).read_to_end(&mut out)?;
    } else if data.starts_with(b"<") || data.starts_with(b"\xef\xbb\xbf<") {
        return Ok(data);
    } else {
        bail!("unsupported compression");
    }
    Ok(out)
}

fn parse_comps(text: &str, comps: &mut Comps) -> Result<()> {
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(text, options)?;
    let child_text = |node: roxmltree::Node, tag: &str| {
        node.children().find(|n| n.has_tag_name(tag)).and_then(|n| n.text()).map(|t| t.trim().to_string())
    };

    for node in doc.root_element().children().filter(|n| n.is_element()) {
        if node.has_tag_name("group") {
            let Some(id) = child_text(node, "id") else {
                continue;
            };
            let packages = comps.groups.entry(id).or_default();
            for list in node.children().filter(|n| n.has_tag_name("packagelist")) {
                for req in list.children().filter(|n| n.has_tag_name("packagereq")) {
                    if matches!(req.attribute("type"), None | Some("mandatory" | "default"))
                        && let Some(name) = req.text()
                    {
                        packages.insert(name.trim().to_string());
                    }
                }
            }
        } else if node.has_tag_name("environment") {
            let Some(id) = child_text(node, "id") else {
                continue;
            };
            let mut env = ParsedEnvironment {
                order: child_text(node, "display_order").and_then(|o| o.parse().ok()),
                ..Default::default()
            };
            for name in node.children().filter(|n| n.has_tag_name("name")) {
                let Some(text) = name.text().map(str::trim) else {
                    continue;
                };
                match name.attribute((XML_NS, "lang")) {
                    Some(lang) => {
                        env.names.insert(lang.to_string(), text.to_string());
                    }
                    None => env.name = text.to_string(),
                }
            }
            if env.name.is_empty() {
                env.name = id.clone();
            }
            for list in node.children().filter(|n| n.has_tag_name("grouplist")) {
                for group in list.children().filter(|n| n.has_tag_name("groupid")) {
                    if let Some(text) = group.text() {
                        env.groups.push(text.trim().to_string());
                    }
                }
            }
            comps.environments.push((id, env));
        }
    }
    Ok(())
}
