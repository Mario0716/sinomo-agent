use crate::{
    google::{Error, Result, require},
    grants::field,
    hosting::{Hosting, Site, expected, version_of},
};
use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Cursor, Read},
    path::Path,
};

const MAX_RAW: u64 = 32 * 1024 * 1024;
pub(crate) fn digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(result, "{byte:02x}").expect("string write");
    }
    result
}
fn valid_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    const EXTENSIONS: &[&str] = &[
        "htm",
        "html",
        "css",
        "js",
        "mjs",
        "json",
        "txt",
        "png",
        "jpg",
        "jpeg",
        "webp",
        "gif",
        "avif",
        "svg",
        "ico",
        "woff",
        "woff2",
        "ttf",
        "pdf",
        "webmanifest",
    ];
    path.encode_utf16().count() <= 512
        && lower
            .rsplit_once('.')
            .is_some_and(|(_, ext)| EXTENSIONS.contains(&ext))
        && lower.split('/').all(|part| {
            !matches!(
                part,
                "firebase.json"
                    | "package.json"
                    | "package-lock.json"
                    | "node_modules"
                    | "credentials.json"
                    | "desktop-oauth-client.json"
            ) && !(part.ends_with(".json")
                && (part.starts_with("client_secret")
                    || part.split("service").skip(1).any(|suffix| {
                        suffix
                            .strip_prefix(|_: char| true)
                            .is_some_and(|tail| tail.starts_with("account"))
                    })))
        })
        && path.split('/').all(|p| {
            p.chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
                && !p.ends_with(['.', ' '])
                && p.chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '))
        })
}
fn block<'a>(data: &mut &'a [u8]) -> Result<&'a [u8]> {
    let (head, tail) = data
        .split_at_checked(4)
        .ok_or("Truncated publication attachment.")?;
    let n = u32::from_be_bytes(head.try_into().unwrap()) as usize;
    let (body, rest) = tail
        .split_at_checked(n)
        .ok_or("Truncated publication attachment.")?;
    *data = rest;
    Ok(body)
}
struct Draft<'a> {
    manifest: BTreeMap<String, String>,
    files: BTreeMap<String, &'a [u8]>,
}
impl<'a> Draft<'a> {
    fn parse(mut bytes: &'a [u8], revision: &str) -> Result<Self> {
        let manifest = block(&mut bytes)?;
        require(
            digest(manifest) == revision,
            "Reviewed draft revision mismatch.",
        )?;
        let manifest: BTreeMap<String, String> = serde_json::from_slice(manifest)
            .map_err(|_| Error::from("Invalid publication manifest."))?;
        require(
            manifest.len() <= 256
                && manifest.contains_key("/index.html")
                && manifest
                    .keys()
                    .all(|p| p.strip_prefix('/').is_some_and(valid_path)),
            "Invalid or private site path in reviewed manifest.",
        )?;
        let mut files = BTreeMap::new();
        let mut counts = BTreeMap::new();
        for hash in manifest.values() {
            *counts.entry(hash).or_insert(0u64) += 1;
        }
        let mut remaining = MAX_RAW;
        for (hash, copies) in counts {
            let gz = block(&mut bytes)?;
            require(digest(gz) == *hash, "Reviewed file hash mismatch.")?;
            let mut decoder = flate2::bufread::GzDecoder::new(Cursor::new(gz));
            let limit = remaining / copies;
            let size = std::io::copy(&mut (&mut decoder).take(limit + 1), &mut std::io::sink())
                .map_err(|_| Error::from("Invalid compressed site file."))?;
            require(
                size <= limit && decoder.into_inner().position() == gz.len() as u64,
                "Invalid compressed site size.",
            )?;
            files.insert(hash.clone(), gz);
            remaining -= size * copies;
        }
        require(
            bytes.is_empty(),
            "Draft exceeds the 32 MiB limit or has trailing content.",
        )?;
        Ok(Self { manifest, files })
    }
}
impl Hosting<'_, '_> {
    pub(crate) async fn publish(
        &mut self,
        target: &Site,
        v: &Value,
        attachment: &Path,
    ) -> Result<Value> {
        let revision = field(v, "revision")?;
        let expected = expected(v)?;
        let data = std::fs::read(attachment)
            .map_err(|_| Error::from("Cannot read reviewed publication attachment."))?;
        let draft = Draft::parse(&data, revision)?;
        let site = &target.site;
        let message = format!("Sinomo revision {revision}");
        self.owned(target).await?;
        let current = self.latest(site).await?;
        if current["message"] == message && current["type"] != "SITE_DISABLE" {
            return Ok(current);
        }
        require(
            &current["name"] == expected,
            "The live release changed. Review it again.",
        )?;
        let created = self
            .post(
                &format!("{}/sites/{site}/versions", self.google.hosting),
                &json!({"config":{}}),
            )
            .await?;
        let version = field(&created, "name")?;
        require(
            version_of(site, version),
            "Unexpected Firebase version name.",
        )?;
        let url = format!("{}/{version}", self.google.hosting);
        let populate = self
            .post(
                &format!("{url}:populateFiles"),
                &json!({"files":draft.manifest}),
            )
            .await?;
        let hashes: Vec<String> = serde_json::from_value(
            populate
                .get("uploadRequiredHashes")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
        .map_err(|_| Error::from("Invalid Firebase upload response."))?;
        let dest = format!("{}/{version}/files", self.google.upload);
        require(
            hashes.is_empty() || populate["uploadUrl"] == dest,
            "Unexpected Firebase upload destination.",
        )?;
        for hash in hashes.iter().collect::<BTreeSet<_>>() {
            let bytes = draft
                .files
                .get(hash)
                .ok_or("Firebase requested a file outside the reviewed draft.")?;
            self.send(Method::POST, &format!("{dest}/{hash}"), |r| {
                r.header("Content-Type", "application/octet-stream")
                    .body(bytes.to_vec())
            })
            .await?;
        }
        let finalised = self
            .call(Method::PATCH, &format!("{url}?updateMask=status"), |r| {
                r.json(&json!({"status":"FINALIZED"}))
            })
            .await?;
        require(
            finalised["name"] == version && finalised["status"] == "FINALIZED",
            "Firebase did not finalize the reviewed version.",
        )?;
        self.owned(target).await?;
        let current = self.latest(site).await?;
        if current["message"] == message && current["type"] != "SITE_DISABLE" {
            return Ok(current);
        }
        require(
            &current["name"] == expected,
            "The live release changed. Review it again.",
        )?;
        self.release(site, Some(version), &message).await
    }
}
