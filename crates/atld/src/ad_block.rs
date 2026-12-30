// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--block-ads on`: apps see an nsswitch.conf whose `hosts` line asks the NSS service `atlblock` (crate atl-nss-block) right after `files`; it answers 0.0.0.0 and :: for the domains of a downloaded list and their subdomains.
//! Every name lookup of an app ends in the host libc's getaddrinfo (ART, translated guest code, WebKit's network process inside the app's sandbox), which follows that file; nothing in the app changes.
//! An app's own resolver (DNS over HTTPS) and a proxy that resolves names are not reached by it.
//!
//! It is the view of every app, not only of those with INTERNET (which alone reach a network): glibc keeps the nsswitch.conf it first read once a process's `/` changes, so a zygote's child keeps the zygote's.
//! The list is downloaded to the cache root, used as it is until [`MAX_AGE`], and is untrusted: only its domains are read.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use atl::AD_LIST_FILE;
use atl_broker::Mount;
use atl_nss_block::{BLOCK_DIR, DOMAINS, MAX_BYTES, SERVICE, compile};

use crate::log;

/// HaGeZi's Multi LIGHT (GPL-3.0; downloaded, never shipped): domains of ad, tracking and telemetry hosts, each with its subdomains.
const LIST_URL: &str =
    "https://raw.githubusercontent.com/hagezi/dns-blocklists/main/wildcard/light-onlydomains.txt";
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const NSSWITCH: &str = "/etc/nsswitch.conf";

/// `nsswitch`'s text with every `hosts` line reordered to `files`, then [`SERVICE`], then the other sources with their actions: the user's `/etc/hosts` still wins, and no name server or resolver service answers before the list.
/// No `hosts` line: glibc's default with the service.
fn with_service(nsswitch: &str) -> String {
    let mut out = String::new();
    let mut found = false;
    for line in nsswitch.lines() {
        let text = line.split('#').next().unwrap_or_default().trim_start();
        let Some(sources) = text.strip_prefix("hosts:") else {
            out.push_str(line);
            out.push('\n');
            continue;
        };
        found = true;
        out.push_str(&hosts_line(sources));
    }
    if !found {
        out.push_str(&hosts_line("files dns"));
    }
    out
}

fn hosts_line(sources: &str) -> String {
    let mut files = false;
    let mut rest = Vec::new();
    // whether the source the next `[actions]` belongs to is kept
    let mut kept = false;
    let mut words = sources.split_whitespace();
    while let Some(word) = words.next() {
        if word.starts_with('[') {
            let mut actions = word.to_owned();
            while !actions.ends_with(']') {
                let Some(more) = words.next() else { break };
                actions.push(' ');
                actions.push_str(more);
            }
            if kept {
                rest.push(actions);
            }
            continue;
        }
        kept = word != "files" && word != SERVICE;
        files |= word == "files";
        if kept {
            rest.push(word.to_owned());
        }
    }
    let first = files.then_some("files").into_iter().chain([SERVICE]);
    let line: Vec<&str> = first.chain(rest.iter().map(String::as_str)).collect();
    format!("hosts: {}\n", line.join(" "))
}

/// Writes `content` as `path` whole: a reader sees the old file or the new one.
fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)
}

/// The files of one run.
#[derive(Debug, Clone)]
pub struct AdBlock {
    /// Apps see it as [`BLOCK_DIR`]: a list replaced inside it holds for the running apps too.
    dir: PathBuf,
    list: PathBuf,
    /// Where an app reads its nsswitch.conf.
    at: PathBuf,
}

impl AdBlock {
    /// Writes the run's nsswitch.conf and domain file into `dir` from the list of `cache_root` (none yet: no domain) and, when that list is missing, bad or old, downloads it on a thread.
    /// None, said once, on a host whose apps cannot be given an nsswitch.conf.
    pub fn start(dir: PathBuf, cache_root: &Path) -> Result<Option<AdBlock>> {
        let at = match fs::canonicalize(NSSWITCH) {
            Ok(p)
                if atl_broker::APP_ROOT_DIRS
                    .iter()
                    .any(|d| p.starts_with(Path::new("/").join(d))) =>
            {
                p
            }
            found => {
                log(format_args!(
                    "block-ads: on, but nothing is blocked: {NSSWITCH} is not a file apps see ({found:?})"
                ));
                return Ok(None);
            }
        };
        let ads = AdBlock {
            at,
            dir,
            list: cache_root.join(AD_LIST_FILE),
        };
        fs::create_dir_all(&ads.dir)?;
        let own = fs::read_to_string(&ads.at).with_context(|| ads.at.display().to_string())?;
        let file = ads.dir.join("nsswitch.conf");
        replace(&file, with_service(&own).as_bytes())
            .with_context(|| file.display().to_string())?;
        let (domains, count, age) = match ads.cached() {
            Ok(Some((domains, count, age))) => (domains, count, Some(age)),
            Ok(None) => (Vec::new(), 0, None),
            Err(e) => {
                log(format_args!("block-ads: {}: {e:#}", ads.list.display()));
                (Vec::new(), 0, None)
            }
        };
        ads.publish(&domains)?;
        match age {
            Some(age) => log(format_args!(
                "block-ads: on, {count} domains, list {} days old",
                age.as_secs() / 86_400
            )),
            None => log(format_args!("block-ads: on, 0 domains, no list yet")),
        }
        if age.is_none_or(|a| a > MAX_AGE) {
            let ads = ads.clone();
            std::thread::Builder::new()
                .name("block-ads".to_owned())
                .spawn(move || match ads.refresh() {
                    Ok(n) => log(format_args!("block-ads: list downloaded, {n} domains")),
                    Err(e) => log(format_args!(
                        "block-ads: the list was not downloaded, the next start tries again: {e:#}"
                    )),
                })?;
        }
        Ok(Some(ads))
    }

    /// The last good list compiled, its domains' number and its age.
    fn cached(&self) -> Result<Option<(Vec<u8>, usize, Duration)>> {
        let modified = match fs::metadata(&self.list) {
            Ok(m) => m.modified()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let (domains, count) = compile(&fs::read(&self.list)?).map_err(|e| anyhow!(e))?;
        // a time ahead of the clock reads as new
        Ok(Some((
            domains,
            count,
            modified.elapsed().unwrap_or_default(),
        )))
    }

    fn publish(&self, domains: &[u8]) -> Result<()> {
        let file = self.dir.join(DOMAINS);
        replace(&file, domains).with_context(|| file.display().to_string())
    }

    fn refresh(&self) -> Result<usize> {
        let body = atl_platform_host::download::get(LIST_URL, MAX_BYTES)?;
        let (domains, count) = compile(&body).map_err(|e| anyhow!(e))?;
        if let Some(parent) = self.list.parent() {
            fs::create_dir_all(parent)?;
        }
        replace(&self.list, &body)?;
        self.publish(&domains)?;
        Ok(count)
    }

    /// The binds every app's view holds: the block dir, and the run's nsswitch.conf over the host's.
    pub fn mounts(&self) -> [Mount; 2] {
        let ro = |host: PathBuf, at: PathBuf| Mount {
            host,
            at,
            writable: false,
        };
        [
            ro(self.dir.clone(), BLOCK_DIR.into()),
            ro(self.dir.join("nsswitch.conf"), self.at.clone()),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_follows_files_and_precedes_every_other_source() {
        for (own, want) in [
            ("hosts: files dns\n", "hosts: files atlblock dns\n"),
            (
                "passwd: files\nhosts:      mymachines resolve [!UNAVAIL=return] files myhostname dns # c\n",
                "passwd: files\nhosts: files atlblock mymachines resolve [!UNAVAIL=return] myhostname dns\n",
            ),
            (
                "hosts: files [NOTFOUND=return SUCCESS=return] mdns4_minimal [NOTFOUND=return] dns\n",
                "hosts: files atlblock mdns4_minimal [NOTFOUND=return] dns\n",
            ),
            ("hosts: dns\n", "hosts: atlblock dns\n"),
            ("hosts: files atlblock dns\n", "hosts: files atlblock dns\n"),
            (
                "passwd: files",
                "passwd: files\nhosts: files atlblock dns\n",
            ),
        ] {
            assert_eq!(with_service(own), want, "{own}");
        }
    }

    #[test]
    fn apps_get_the_block_dir_and_the_nsswitch_conf() {
        let ads = AdBlock {
            dir: "/r/block-ads".into(),
            list: "/c/ad-hosts.txt".into(),
            at: NSSWITCH.into(),
        };
        let seen: Vec<_> = ads
            .mounts()
            .into_iter()
            .map(|m| (m.host, m.at, m.writable))
            .collect();
        assert_eq!(
            seen,
            [
                ("/r/block-ads".into(), BLOCK_DIR.into(), false),
                ("/r/block-ads/nsswitch.conf".into(), NSSWITCH.into(), false),
            ]
        );
    }
}
