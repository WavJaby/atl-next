// SPDX-License-Identifier: AGPL-3.0-or-later
//! The process's HTTP proxy for the web engine: Chromium's ProxyConfigServiceAndroid reads `http.proxyHost`, `http.proxyPort`, `http.nonProxyHosts`, which ActivityThread and Proxy.setHttpProxyConfiguration keep.
//! Chromium also listens to PROXY_CHANGE; here the properties are read again before each load, reload, history step and page navigation, so requests an open page makes by itself keep the old proxy until then.

use atl_platform_ui::webview::WebProxy;

/// Reached directly under every proxy: Chromium's implicit bypass rules (net/proxy_resolution/proxy_bypass_rules.cc) and DefaultProxySelector's defaults.
const LOCAL: [&str; 3] = ["localhost", "127.0.0.0/8", "::1"];

/// The engine's proxy for the three properties; `None` = direct.
pub(crate) fn of_properties(
    host: Option<&str>,
    port: Option<&str>,
    non_proxy_hosts: Option<&str>,
) -> Option<WebProxy> {
    let host = host.filter(|h| !h.is_empty())?;
    // ProxyServer's default for the http scheme
    let port: u16 = port.and_then(|p| p.parse().ok()).unwrap_or(80);
    let listed = non_proxy_hosts.unwrap_or_default().split('|');
    Some(WebProxy {
        uri: format!("http://{host}:{port}"),
        direct: LOCAL
            .into_iter()
            .map(str::to_owned)
            .chain(listed.filter_map(direct))
            .collect(),
    })
}

/// A nonProxyHosts pattern in the engine's syntax: `10.1.*` is the network 10.1.0.0/16; names pass as they are.
fn direct(pattern: &str) -> Option<String> {
    let Some(prefix) = pattern.strip_suffix(".*") else {
        return (!pattern.is_empty()).then(|| pattern.to_owned());
    };
    let octets: Vec<&str> = prefix.split('.').collect();
    let known = octets.len();
    (known < 4 && octets.iter().all(|o| o.parse::<u8>().is_ok())).then(|| {
        let padded: Vec<&str> = octets.into_iter().chain(["0"; 3]).take(4).collect();
        format!("{}/{}", padded.join("."), known * 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_host_is_direct() {
        assert_eq!(of_properties(None, None, None), None);
        assert_eq!(of_properties(Some(""), Some("0"), Some("")), None);
    }

    #[test]
    fn the_exclusions_reach_the_engine_in_its_syntax() {
        let p = of_properties(
            Some("127.0.0.1"),
            Some("3128"),
            Some("lan|*.lan|10.1.*|192.168.7.*|10.0.0.5"),
        )
        .expect("a proxy");
        assert_eq!(p.uri, "http://127.0.0.1:3128");
        assert_eq!(
            p.direct,
            [
                "localhost",
                "127.0.0.0/8",
                "::1",
                "lan",
                "*.lan",
                "10.1.0.0/16",
                "192.168.7.0/24",
                "10.0.0.5"
            ]
        );
    }
}
