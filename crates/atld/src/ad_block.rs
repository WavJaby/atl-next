// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--block-ads on`: apps with INTERNET see the host's `/etc/hosts` followed by the ad hosts of a downloaded list, at 0.0.0.0 and ::.
//! Every name lookup of an app ends in the host libc's getaddrinfo (ART, translated guest code, WebKit's network process inside the app's sandbox), which reads that file; nothing in the app changes.
//! An app's own resolver (DNS over HTTPS) and a proxy that resolves names are not reached by it.
//!
//! The list is downloaded to the cache root, used as it is until [`MAX_AGE`], and is untrusted: only its host names are read.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use atl::AD_LIST_FILE;
use atl_broker::{Mount, Right};

use crate::log;

/// AdAway's default blocklist (CC BY 3.0): hosts of mobile ad and some analytics providers.
const LIST_URL: &str = "https://adaway.org/hosts.txt";
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Four times the list's size at its choice (243 KB).
const MAX_BYTES: usize = 1 << 20;
/// glibc reads the hosts file on every lookup: 6500 hosts cost 2.3 ms on a riscv64 board (SiFive P870), so about this many stay within 5 ms.
const MAX_HOSTS: usize = 14_000;
/// Names on one line: a line per name costs 3 times as much to read. A line stays inside glibc's first lookup buffer (1024 bytes), over which it starts again with a bigger one.
const NAMES_PER_LINE: usize = 16;
const LINE_BYTES: usize = 400;

const HOSTS: &str = "/etc/hosts";
const NSSWITCH: &str = "/etc/nsswitch.conf";

/// Never blocked, with their subdomains, though the list holds them: push messages, crash reports and in-app purchase, without which a game loses what it does for the user.
const KEEP: &[&str] = &[
    // push
    "appboy.com",
    "appboy-images.com",
    "appboycdn.com",
    "braze.com",
    "braze.eu",
    "cleverpush.com",
    "gepush.com",
    "growthpush.com",
    "jpush.cn",
    "jpush.io",
    "leanplum.com",
    "push.mob.com",
    "pushnami.com",
    "pushwoosh.com",
    "pushwoosh.g5e.com",
    "urbanairship.com",
    "wonderpush.com",
    // crash reports
    "bugsnag.appstore.a2z.com",
    "crash.163.com",
    "crasheye.cn",
    "sentry.io",
    "sentry.justwatch.com",
    // purchase
    "payment.yodo1api.com",
];

/// Whether `name` is a host name a list may block: dotted, not an address, not the machine's own, not [`KEEP`]'s.
fn blockable(name: &str) -> bool {
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let top = name.rsplit('.').next().unwrap_or_default();
    let under = |d: &str| {
        name.strip_suffix(d)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    };
    name.len() <= 253
        && name.contains('.')
        && name.split('.').all(label)
        // also every dotted address
        && !top.bytes().all(|b| b.is_ascii_digit())
        && top != "localhost"
        && top != "localdomain"
        && !KEEP.iter().any(|d| under(d))
}

/// The names of each `<address> <name>...` line, lower case; comments and lines that start with no address are skipped.
fn names(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines().flat_map(|line| {
        let mut words = line
            .split('#')
            .next()
            .unwrap_or_default()
            .split_whitespace();
        // an address the list gives is never used
        let addressed = words.next().is_some_and(|w| w.parse::<IpAddr>().is_ok());
        words
            .filter(move |_| addressed)
            .map(str::to_ascii_lowercase)
    })
}

/// The hosts a downloaded list blocks. An error when it holds none (an error page, another format) or more than [`MAX_HOSTS`].
fn parse(list: &[u8]) -> Result<BTreeSet<String>> {
    ensure!(list.len() <= MAX_BYTES, "over {MAX_BYTES} bytes");
    let text = std::str::from_utf8(list).context("not UTF-8")?;
    let mut hosts = BTreeSet::new();
    for name in names(text).filter(|n| blockable(n)) {
        hosts.insert(name);
        ensure!(hosts.len() <= MAX_HOSTS, "over {MAX_HOSTS} hosts");
    }
    ensure!(!hosts.is_empty(), "no host in it");
    Ok(hosts)
}

/// The hosts file apps see: `own` (the host's) then `blocked`, without the names `own` gives itself, so the user's entry wins.
fn render(own: &str, blocked: &BTreeSet<String>) -> String {
    let named: BTreeSet<String> = names(own).collect();
    let mut out = own.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    let mut line = String::new();
    let mut held = 0;
    let mut flush = |line: &mut String, held: &mut usize| {
        if *held > 0 {
            for address in ["0.0.0.0", "::"] {
                out.push_str(address);
                out.push_str(line);
                out.push('\n');
            }
            line.clear();
            *held = 0;
        }
    };
    for name in blocked.iter().filter(|n| !named.contains(*n)) {
        if held == NAMES_PER_LINE || line.len() + name.len() >= LINE_BYTES {
            flush(&mut line, &mut held);
        }
        line.push(' ');
        line.push_str(name);
        held += 1;
    }
    flush(&mut line, &mut held);
    out
}

/// Whether nsswitch.conf has glibc read the hosts file before it asks a name server (no file: glibc's default `files dns`).
fn reads_files(nsswitch: &str) -> bool {
    let Some(sources) = nsswitch.lines().find_map(|l| {
        l.split('#')
            .next()
            .unwrap_or_default()
            .trim()
            .strip_prefix("hosts:")
    }) else {
        return true;
    };
    sources
        .split_whitespace()
        .find(|s| *s == "files" || *s == "dns")
        == Some("files")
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
    /// What the zygote's view holds: the merged file is replaced inside it, so each later spawn binds the newest.
    dir: PathBuf,
    list: PathBuf,
    /// The host's hosts file as it was at atld's start.
    own: String,
    /// Where an app reads it.
    at: PathBuf,
}

impl AdBlock {
    /// Writes the run's hosts file into `dir` from the list of `cache_root` (none yet: the host's own lines only) and, when that list is missing or old, downloads it on a thread.
    /// None, said once, on a host whose apps cannot be given one.
    pub fn start(dir: PathBuf, cache_root: &Path) -> Result<Option<AdBlock>> {
        let at = match fs::canonicalize(HOSTS) {
            Ok(p)
                if atl_broker::APP_ROOT_DIRS
                    .iter()
                    .any(|d| p.starts_with(Path::new("/").join(d))) =>
            {
                p
            }
            found => {
                log(format_args!(
                    "block-ads: on, but nothing is blocked: {HOSTS} is not a file apps see ({found:?})"
                ));
                return Ok(None);
            }
        };
        if fs::read_to_string(NSSWITCH).is_ok_and(|t| !reads_files(&t)) {
            log(format_args!(
                "block-ads: on, but nothing may be blocked: the hosts line of {NSSWITCH} does not read `files` before `dns`"
            ));
        }
        let ads = AdBlock {
            own: fs::read_to_string(&at).with_context(|| at.display().to_string())?,
            at,
            dir,
            list: cache_root.join(AD_LIST_FILE),
        };
        fs::create_dir_all(&ads.dir)?;
        let (hosts, age) = match ads.cached() {
            Ok(Some(found)) => (found.0, Some(found.1)),
            Ok(None) => (BTreeSet::new(), None),
            Err(e) => {
                log(format_args!("block-ads: {}: {e:#}", ads.list.display()));
                (BTreeSet::new(), None)
            }
        };
        ads.publish(&hosts)?;
        match age {
            Some(age) => log(format_args!(
                "block-ads: on, {} hosts, list {} days old",
                hosts.len(),
                age.as_secs() / 86_400
            )),
            None => log(format_args!("block-ads: on, 0 hosts, no list yet")),
        }
        if age.is_none_or(|a| a > MAX_AGE) {
            let ads = ads.clone();
            std::thread::Builder::new()
                .name("block-ads".to_owned())
                .spawn(move || match ads.refresh() {
                    Ok(n) => log(format_args!("block-ads: list downloaded, {n} hosts")),
                    Err(e) => log(format_args!(
                        "block-ads: the list was not downloaded, the next start tries again: {e:#}"
                    )),
                })?;
        }
        Ok(Some(ads))
    }

    /// The last good list and its age.
    fn cached(&self) -> Result<Option<(BTreeSet<String>, Duration)>> {
        let modified = match fs::metadata(&self.list) {
            Ok(m) => m.modified()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // a time ahead of the clock reads as new
        Ok(Some((
            parse(&fs::read(&self.list)?)?,
            modified.elapsed().unwrap_or_default(),
        )))
    }

    fn publish(&self, hosts: &BTreeSet<String>) -> Result<()> {
        let file = self.dir.join("hosts");
        replace(&file, render(&self.own, hosts).as_bytes())
            .with_context(|| file.display().to_string())
    }

    fn refresh(&self) -> Result<usize> {
        let body = atl_platform_host::download::get(LIST_URL, MAX_BYTES)?;
        let hosts = parse(&body)?;
        if let Some(parent) = self.list.parent() {
            fs::create_dir_all(parent)?;
        }
        replace(&self.list, &body)?;
        self.publish(&hosts)?;
        Ok(hosts.len())
    }

    /// The dir the zygote's view must hold.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The bind of the run's hosts file over an app's own, for one that holds `rights`: without INTERNET it sees the host's, as with the switch off.
    pub fn mount(&self, rights: &[Right]) -> Option<Mount> {
        rights.contains(&Right::Net).then(|| Mount {
            host: self.dir.join("hosts"),
            at: self.at.clone(),
            writable: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn a_list_gives_only_valid_dotted_names_that_may_be_blocked() {
        let list = "# comment\n\
            127.0.0.1  localhost localhost.localdomain ip6-localhost\n\
            0.0.0.0 0.0.0.0\n\
            127.0.0.1 Ads.Example.com # trailing\n\
            10.1.2.3 two.example.net three.example.net\n\
            not-an-address four.example.net\n\
            127.0.0.1 nodot .lead.example.com trail.example.com. a..b.com bad/slash.com x.localhost\n\
            127.0.0.1 api.pushwoosh.com pushwoosh.com notpushwoosh.com o1.ingest.sentry.io\n\
            <html> 404\n";
        assert_eq!(
            parse(list.as_bytes()).expect("parse"),
            set(&[
                "ads.example.com",
                "two.example.net",
                "three.example.net",
                "notpushwoosh.com"
            ])
        );
        let long = format!("127.0.0.1 {}.com\n", "a".repeat(64));
        assert!(parse(long.as_bytes()).is_err());
    }

    #[test]
    fn a_list_without_hosts_or_over_a_cap_is_refused() {
        assert!(parse(b"<html>not a list</html>").is_err());
        assert!(parse(&[0xff, 0xfe]).is_err());
        assert!(parse(&vec![b'#'; MAX_BYTES + 1]).is_err());
        let many: String = (0..=MAX_HOSTS)
            .map(|i| format!("0.0.0.0 a{i}.example.com\n"))
            .collect();
        assert!(parse(many.as_bytes()).is_err());
    }

    #[test]
    fn the_hosts_file_keeps_the_hosts_own_lines_first_and_the_users_names() {
        let own = "127.0.0.1 localhost\n10.0.0.1 mine.example.com";
        let out = render(own, &set(&["a.example.com", "mine.example.com"]));
        assert_eq!(
            out,
            format!("{own}\n0.0.0.0 a.example.com\n:: a.example.com\n")
        );
        assert_eq!(render("", &BTreeSet::new()), "");
    }

    #[test]
    fn lines_stay_within_the_names_and_bytes_a_line_takes() {
        let many: BTreeSet<String> = (0..100)
            .map(|i| format!("h{i:03}.example.com"))
            .chain((0..10).map(|i| format!("{}{i}.example.com", "x".repeat(60))))
            .collect();
        let out = render("", &many);
        for line in out.lines() {
            assert!(line.split(' ').count() <= 1 + NAMES_PER_LINE, "{line}");
            assert!(line.len() < LINE_BYTES + "0.0.0.0".len(), "{line}");
        }
        let v4: BTreeSet<String> = names(&out).collect();
        assert_eq!(v4, many);
    }

    #[test]
    fn only_an_app_with_internet_gets_the_hosts_file() {
        let ads = AdBlock {
            dir: "/r/block-ads".into(),
            list: "/c/ad-hosts.txt".into(),
            own: String::new(),
            at: HOSTS.into(),
        };
        assert_eq!(ads.mount(&[Right::RecordAudio]), None);
        let mount = ads.mount(&[Right::Net]).expect("a bind");
        assert_eq!(
            (mount.host, mount.at, mount.writable),
            ("/r/block-ads/hosts".into(), HOSTS.into(), false)
        );
    }

    #[test]
    fn files_must_come_before_dns() {
        assert!(reads_files("hosts: files dns\n"));
        assert!(reads_files(
            "passwd: files\nhosts:      mymachines resolve [!UNAVAIL=return] files myhostname dns\n"
        ));
        assert!(reads_files("passwd: files\n"));
        assert!(!reads_files("hosts: dns files\n"));
        assert!(!reads_files("hosts: dns\n"));
    }
}
