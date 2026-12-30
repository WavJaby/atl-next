// SPDX-License-Identifier: AGPL-3.0-or-later
//! A list of blocked domains: a listed domain blocks itself and every subdomain, except under [`KEEP`].
//! atld compiles a downloaded list ([`compile`]) into the file [`DOMAINS`] of [`BLOCK_DIR`]; the NSS service `atlblock` ([`nss`]) answers 0.0.0.0 / :: for a name [`blocked`] by it.

pub mod nss;

/// Where an app sees atld's block dir.
pub const BLOCK_DIR: &str = "/run/atl-block";
/// The compiled list in the block dir.
pub const DOMAINS: &str = "domains";
/// glibc's service name in nsswitch.conf.
pub const SERVICE: &str = "atlblock";
/// The file name glibc dlopens for [`SERVICE`].
pub const MODULE_FILE: &str = "libnss_atlblock.so.2";

/// Cap on a downloaded and on a compiled list: four times the list's size at its choice (2.08 MB), so it can grow, and an endless answer fills neither memory nor disk.
pub const MAX_BYTES: usize = 8 << 20;
/// DNS's limits on a name and on a label (RFC 1035 2.3.4), in text form.
const MAX_NAME: usize = 253;
const MAX_LABEL: usize = 63;

/// Never blocked, with their subdomains, though a list holds them or a parent: push messages, crash reports and in-app purchase, without which a game loses what it does for the user.
pub const KEEP: &[&str] = &[
    // push
    "appboy.com",
    "appboy-images.com",
    "appboycdn.com",
    "braze.com",
    "braze.eu",
    "cleverpush.com",
    "gepush.com",
    "getui.cn",
    "getui.com",
    "getui.net",
    "growthpush.com",
    "igexin.com",
    "jiguang.cn",
    "jpush.cn",
    "jpush.io",
    "leanplum.com",
    "msg.umeng.com",
    "push.mob.com",
    "pushnami.com",
    "pushwoosh.com",
    "pushwoosh.g5e.com",
    "urbanairship.com",
    "wonderpush.com",
    // crash reports
    "android.bugly.tencent.com",
    "bugsnag.appstore.a2z.com",
    "crash.163.com",
    "crasheye.cn",
    "errlog.umeng.com",
    "sentry.io",
    "sentry.justwatch.com",
    // purchase
    "ecommerce.iap.unity3d.com",
    "payment.yodo1api.com",
];

/// Whether `name` (lower case) is a domain a list may name: dotted, labels of letters, digits, `-`, `_`, not an address, not the machine's own.
fn is_domain(name: &str) -> bool {
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= MAX_LABEL
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    };
    let top = name.rsplit('.').next().unwrap_or_default();
    name.len() <= MAX_NAME
        && name.contains('.')
        && name.split('.').all(label)
        // also every dotted address
        && !top.bytes().all(|b| b.is_ascii_digit())
        && top != "localhost"
        && top != "localdomain"
}

/// The compiled form of a downloaded list (one domain a line, `#` comments): the domains, lower case, sorted by bytes, each once, each ended by `\n`; and their number.
/// The list is untrusted. Refused: over [`MAX_BYTES`], not UTF-8, no domain, or more lines that are no domain than domains (an error page, another format).
pub fn compile(list: &[u8]) -> Result<(Vec<u8>, usize), &'static str> {
    if list.len() > MAX_BYTES {
        return Err("over the size cap");
    }
    let text = std::str::from_utf8(list).map_err(|_| "not UTF-8")?;
    let mut domains = std::collections::BTreeSet::new();
    let (mut good, mut bad) = (0usize, 0usize);
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let name = line.to_ascii_lowercase();
        if is_domain(&name) {
            good += 1;
            domains.insert(name);
        } else {
            bad += 1;
        }
    }
    if good == 0 || bad > good {
        return Err("not a list of domains");
    }
    let count = domains.len();
    let mut out = Vec::new();
    for d in domains {
        out.extend_from_slice(d.as_bytes());
        out.push(b'\n');
    }
    Ok((out, count))
}

/// Whether the sorted lines of `domains` hold `name`. Any bytes end the search: each step narrows it.
fn holds(domains: &[u8], name: &[u8]) -> bool {
    let (mut lo, mut hi) = (0, domains.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        // the line around `mid`; `lo` is a line's start
        let start = domains
            .get(lo..mid)
            .and_then(|b| b.iter().rposition(|&c| c == b'\n'))
            .map_or(lo, |i| lo + i + 1);
        let rest = domains.get(mid..).unwrap_or_default();
        let end = mid + rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
        match domains.get(start..end).unwrap_or_default().cmp(name) {
            std::cmp::Ordering::Less => lo = end + 1,
            std::cmp::Ordering::Greater => hi = start,
            std::cmp::Ordering::Equal => return true,
        }
    }
    false
}

/// `name` and each of its parent domains.
fn with_parents(name: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::successors(Some(name), |n| {
        let dot = n.iter().position(|&c| c == b'.')?;
        n.get(dot + 1..)
    })
}

/// Whether the compiled list `domains` blocks `name` (any case, a final dot allowed): it or a parent domain is listed, and neither it nor a parent is in [`KEEP`].
pub fn blocked(domains: &[u8], name: &[u8]) -> bool {
    let name = name.strip_suffix(b".").unwrap_or(name);
    let mut lower = [0u8; MAX_NAME];
    let Some(lower) = lower.get_mut(..name.len()) else {
        return false;
    };
    lower.copy_from_slice(name);
    lower.make_ascii_lowercase();
    if with_parents(lower).any(|d| KEEP.iter().any(|k| k.as_bytes() == d)) {
        return false;
    }
    with_parents(lower).any(|d| holds(domains, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiled(list: &str) -> Vec<u8> {
        compile(list.as_bytes()).expect("compile").0
    }

    #[test]
    fn a_list_gives_its_valid_domains_sorted_and_once() {
        let list = "# comment\n\
            b.example.com\n\
            Ads.Example.com # trailing\n\
            b.example.com\n\
            a_b.example.net\n\
            z-1.example.org\n\
            nodot\n\
            .lead.example.com\n\
            a..b.com\n\
            bad/slash.com\n\
            10.1.2.3\n";
        let (out, count) = compile(list.as_bytes()).expect("compile");
        assert_eq!(
            out,
            b"a_b.example.net\nads.example.com\nb.example.com\nz-1.example.org\n"
        );
        assert_eq!(count, 4);
    }

    #[test]
    fn an_error_page_another_format_or_an_oversize_list_is_refused() {
        assert!(
            compile(b"<html>\n<head><title>404</title></head>\nexample.com\n</html>\n").is_err()
        );
        assert!(compile(b"127.0.0.1 ads.example.com\n127.0.0.1 b.example.com\n").is_err());
        assert!(compile(b"# only comments\n").is_err());
        assert!(compile(&[0xff, 0xfe]).is_err());
        assert!(compile(&vec![b'#'; MAX_BYTES + 1]).is_err());
        let long_label = format!("{}.com\n", "a".repeat(64));
        assert!(compile(long_label.as_bytes()).is_err());
    }

    #[test]
    fn a_listed_domain_blocks_itself_and_its_subdomains_only() {
        let list = compiled("vungle.com\nads.example.com\nliftoff-creatives.io\n");
        for name in [
            "vungle.com",
            "adx.ads.vungle.com",
            "CDN-LB.Vungle.COM.",
            "cdn.liftoff-creatives.io",
            "ads.example.com",
        ] {
            assert!(blocked(&list, name.as_bytes()), "{name}");
        }
        for name in [
            "notvungle.com",
            "example.com",
            "com",
            "vungle.com.example.org",
            "liftoff.io",
            "",
            ".",
        ] {
            assert!(!blocked(&list, name.as_bytes()), "{name}");
        }
        assert!(!blocked(&list, "a.".repeat(200).as_bytes()));
    }

    #[test]
    fn a_kept_domain_stays_under_a_blocked_parent() {
        let list = compiled("a2z.com\nsentry.io\nmob.com\n");
        assert!(blocked(&list, b"x.a2z.com"));
        assert!(blocked(&list, b"ad.mob.com"));
        for name in [
            "bugsnag.appstore.a2z.com",
            "x.bugsnag.appstore.a2z.com",
            "o1.ingest.sentry.io",
            "push.mob.com",
        ] {
            assert!(!blocked(&list, name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn every_line_of_a_list_is_found_and_garbage_ends() {
        let names: Vec<String> = (0..500).map(|i| format!("h{i}.example.com")).collect();
        let list = compiled(&names.join("\n"));
        for n in &names {
            assert!(holds(&list, n.as_bytes()), "{n}");
        }
        assert!(!holds(&list, b"a.example.com"));
        assert!(!holds(&list, b"z.example.com"));
        for garbage in [&b"\n\n\n"[..], b"no newline", &[0xff; 64], b""] {
            assert!(!holds(garbage, b"a.example.com"));
        }
    }
}
