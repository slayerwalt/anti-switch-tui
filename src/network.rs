use std::{fmt, path::Path, time::Duration};

use anyhow::{anyhow, Context, Result};
use reqwest::{blocking::ClientBuilder, redirect::Policy, Proxy, Url};
use serde::{Deserialize, Serialize};

use crate::store;

const FILE: &str = "proxy.json";
pub(crate) const MAX_PROXY_BYTES: usize = 4096;
const INVALID_ADDRESS: &str = "代理地址无效。请填写带协议的主机地址，例如 http://127.0.0.1:7890。";

#[derive(Serialize, Deserialize)]
struct ProxyFile {
    url: String,
}

#[derive(Clone, Default)]
pub(crate) struct RequestProxy(Option<Url>);

impl RequestProxy {
    pub(crate) fn parse(value: &str) -> Result<Self, &'static str> {
        if value.is_empty() {
            return Ok(Self::default());
        }
        if value.len() > MAX_PROXY_BYTES {
            return Err("代理地址超过 4 KiB 上限。");
        }
        let (_, authority) = value.split_once("://").ok_or(INVALID_ADDRESS)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        if authority.is_empty()
            || authority.contains(['/', '\\', '?', '#'])
            || value.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(INVALID_ADDRESS);
        }
        let url = Url::parse(value).map_err(|_| INVALID_ADDRESS)?;
        if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") {
            return Err("代理协议支持 HTTP、HTTPS、SOCKS5 和 SOCKS5H。");
        }
        // reqwest's proxy matcher ignores endpoints it cannot convert to an HTTP URI.
        if !url.has_host() || url.port() == Some(0) || url.as_str().parse::<http::Uri>().is_err() {
            return Err(INVALID_ADDRESS);
        }
        if url.as_str().len() > MAX_PROXY_BYTES {
            return Err("代理地址超过 4 KiB 上限。");
        }
        Ok(Self(Some(url)))
    }

    pub(crate) fn load(directory: &Path) -> Result<Self> {
        let Some(bytes) =
            store::read_private_file(&directory.join(FILE), "请求代理设置文件", 32 * 1024)?
        else {
            return Ok(Self::default());
        };
        let file: ProxyFile = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow!("代理设置文件格式无效，请在设置页重新保存。"))?;
        Self::parse(&file.url).map_err(anyhow::Error::msg)
    }

    pub(crate) fn save(&self, directory: &Path) -> Result<()> {
        let file = ProxyFile {
            url: self.address().to_owned(),
        };
        store::private_dir(directory)?;
        store::atomic_write(&directory.join(FILE), &serde_json::to_vec(&file)?)
            .context("无法保存请求代理设置。")
    }

    // Only used by private storage and the masked editor.
    pub(crate) fn address(&self) -> &str {
        self.0.as_ref().map_or("", Url::as_str)
    }

    pub(crate) fn client_builder(&self) -> Result<ClientBuilder> {
        let builder = ClientBuilder::new()
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15));
        match &self.0 {
            Some(url) => Ok(builder
                .proxy(Proxy::all(url.clone()).map_err(|_| anyhow!("无法应用请求代理设置。"))?)),
            None => Ok(builder),
        }
    }
}

impl fmt::Display for RequestProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(url) = &self.0 else {
            return f.write_str("跟随环境代理");
        };
        write!(
            f,
            "{}://{}",
            url.scheme(),
            url.host_str().unwrap_or_default()
        )?;
        if let Some(port) = url.port() {
            write!(f, ":{port}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for RequestProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::{Addrs, Name, Resolve, Resolving};
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::{Arc, Mutex},
    };

    #[test]
    fn proxy_settings_round_trip_privately_and_can_be_cleared() {
        let temp = crate::test_support::temp_dir();
        let dir = temp.path().join("data");
        assert!(RequestProxy::load(&dir).unwrap().address().is_empty());
        assert!(!dir.exists());

        let proxy = RequestProxy::parse("http://sample-user:sample-pass@[::1]:7890").unwrap();
        proxy.save(&dir).unwrap();
        let loaded = RequestProxy::load(&dir).unwrap();
        assert_eq!(loaded.address(), proxy.address());
        assert_eq!(loaded.to_string(), "http://[::1]:7890");
        assert_eq!(format!("{loaded:?}"), "http://[::1]:7890");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(dir.join(FILE)).unwrap().permissions().mode() & 0o777,
            0o600
        );

        RequestProxy::default().save(&dir).unwrap();
        assert!(RequestProxy::load(&dir).unwrap().address().is_empty());
        assert!(!fs::read_to_string(dir.join(FILE))
            .unwrap()
            .contains("sample-pass"));
        assert!(!dir.join("accounts.json").exists());
    }

    #[test]
    fn invalid_proxy_settings_never_expose_input_or_fall_back() {
        for address in [
            "127.0.0.1:7890",
            "http://",
            "http:///missing-host",
            "ftp://private:secret@host",
            "http://host:99999",
            "http://host:0",
            "http://host/a/..",
            "http://host?secret",
            "http://host/#secret",
            "http://with space",
            "http://user:secret@host\nother",
            "http://user:secret@host\\other",
            "http://host\"secret",
        ] {
            let error = RequestProxy::parse(address).unwrap_err();
            assert!(!error.contains("secret"));
        }
        let temp = crate::test_support::temp_dir();
        fs::write(temp.path().join(FILE), br#"{"url": "secret""#).unwrap();
        let error = RequestProxy::load(temp.path()).unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }

    #[derive(Default)]
    struct MockDns(Mutex<Vec<String>>);

    impl Resolve for MockDns {
        fn resolve(&self, name: Name) -> Resolving {
            self.0.lock().unwrap().push(name.as_str().to_owned());
            Box::pin(async { Ok(Box::new(std::iter::empty()) as Addrs) })
        }
    }

    #[test]
    fn https_requests_select_the_configured_proxy_for_each_supported_scheme() {
        // No addresses are returned, so reqwest can select its route without opening a connection.
        for scheme in ["http", "https", "socks5", "socks5h"] {
            let proxy =
                RequestProxy::parse(&format!("{scheme}://user:pass@proxy.invalid:8181")).unwrap();
            let dns = Arc::new(MockDns::default());
            let client = proxy
                .client_builder()
                .unwrap()
                .dns_resolver(dns.clone())
                .build()
                .unwrap();
            assert!(client.get("https://upstream.invalid/").send().is_err());
            let expected = if scheme == "socks5" {
                vec!["upstream.invalid", "proxy.invalid"]
            } else {
                vec!["proxy.invalid"]
            };
            assert_eq!(*dns.0.lock().unwrap(), expected, "{scheme}");
        }
    }
}
