//! Bounded asynchronous networking shared by Markdown and Quick Look images.
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use futures_lite::AsyncReadExt as _;
use http_client::{AsyncBody, HttpClient, RedirectPolicy, Request, RequestTimeout, Response, http};

const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

/// One pooled HTTP client and one bounded network executor.
#[derive(Debug)]
pub struct Client {
    runtime: Option<tokio::runtime::Runtime>,
    executor: tokio::runtime::Handle,
    client: reqwest::Client,
    slots: Arc<async_lock::Semaphore>,
    local: bool,
}

impl Client {
    /// Create one network worker and a pooled, bounded TLS client that only reaches the
    /// public internet.
    ///
    /// Document images load without a click, so neither the URL, a redirect nor the
    /// addresses a hostname resolves to may point at this computer or the local network
    /// (a router, a printer, a cloud metadata endpoint).
    /// # Errors
    /// Returns an error if the executor or TLS client cannot be constructed.
    pub fn new() -> Result<Self, NetworkError> {
        Self::build(false)
    }

    /// Like [`Client::new`], but also reaches loopback and local network addresses.
    ///
    /// Only for trusted endpoints such as test servers; never for document content.
    /// # Errors
    /// Returns an error if the executor or TLS client cannot be constructed.
    pub fn with_local_network() -> Result<Self, NetworkError> {
        Self::build(true)
    }

    fn build(local: bool) -> Result<Self, NetworkError> {
        // Finish fallible TLS setup before owning a runtime, so an error cannot
        // invoke Tokio's blocking destructor inside the caller's executor.
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("Pecan/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect_policy(redirect_policy(10, local))
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(30));
        if !local {
            // Filtering resolved addresses also covers DNS rebinding: the connection
            // uses exactly the addresses that passed the check.
            builder = builder.dns_resolver(Arc::new(PublicResolver));
        }
        let client = builder
            .build()
            .context("creating TLS client")
            .map_err(NetworkError::new)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("pecan-network")
            .enable_all()
            .build()
            .context("creating network executor")
            .map_err(NetworkError::new)?;
        Ok(Self {
            executor: runtime.handle().clone(),
            runtime: Some(runtime),
            client,
            slots: Arc::new(async_lock::Semaphore::new(2)),
            local,
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // A caller can release its last client inside another async executor.
        // Tokio's blocking Runtime destructor would panic in that context.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
impl HttpClient for Client {
    fn user_agent(&self) -> Option<&http::HeaderValue> {
        None
    }
    fn proxy(&self) -> Option<&url::Url> {
        None
    }
    fn send(
        &self,
        request: Request<AsyncBody>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Response<AsyncBody>>> + Send>> {
        let client = self.client.clone();
        let slots = self.slots.clone();
        let local = self.local;
        let job = CancelOnDrop(self.executor.spawn(async move {
            let _permit = slots.acquire().await;
            let (parts, body) = request.into_parts();
            let url = url::Url::parse(&parts.uri.to_string()).context("invalid URL")?;
            ensure!(
                local || !is_internal(&url),
                "refusing a request to a local network address"
            );
            let redirect = match parts.extensions.get::<RedirectPolicy>() {
                Some(RedirectPolicy::NoFollow) => reqwest::redirect::Policy::none(),
                Some(RedirectPolicy::FollowLimit(count)) => redirect_policy(*count as usize, local),
                _ => redirect_policy(10, local),
            };
            let timeout = parts
                .extensions
                .get::<RequestTimeout>()
                .map_or(Duration::from_secs(30), |timeout| {
                    timeout.0.min(Duration::from_secs(30))
                });
            let mut payload = Vec::new();
            body.take(MAX_BODY_BYTES + 1)
                .read_to_end(&mut payload)
                .await?;
            ensure!(
                payload.len() as u64 <= MAX_BODY_BYTES,
                "request exceeds 16 MiB"
            );
            let mut response = client
                .request(parts.method, url)
                .headers(parts.headers)
                .body(payload)
                .redirect_policy(redirect)
                .timeout(timeout)
                .send()
                .await
                .context("downloading image")?;
            ensure!(
                response
                    .content_length()
                    .is_none_or(|size| size <= MAX_BODY_BYTES),
                "image exceeds 16 MiB"
            );
            let mut result = Response::builder().status(response.status());
            *result.headers_mut().context("constructing HTTP response")? =
                response.headers().clone();
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                ensure!(
                    bytes.len().saturating_add(chunk.len()) as u64 <= MAX_BODY_BYTES,
                    "image exceeds 16 MiB"
                );
                bytes.extend_from_slice(&chunk);
            }
            Ok(result.body(bytes.into())?)
        }));
        Box::pin(async move {
            let mut job = job;
            (&mut job.0).await.context("image download task")?
        })
    }
}

/// Follow at most `limit` redirects that neither downgrade HTTPS nor, unless `local`,
/// reach the local network.
///
/// Only address literals and `localhost` are recognized here; [`PublicResolver`] checks
/// the addresses that hostnames resolve to.
fn redirect_policy(limit: usize, local: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > limit {
            return attempt.error("too many redirects");
        }
        let decision = match attempt.previous().last() {
            Some(previous) => redirect_allowed(previous, attempt.url(), local),
            None => Ok(()),
        };
        match decision {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    })
}

fn redirect_allowed(
    previous: &url::Url,
    target: &url::Url,
    local: bool,
) -> Result<(), &'static str> {
    if previous.scheme() == "https" && target.scheme() != "https" {
        return Err("refusing a redirect from HTTPS to an insecure URL");
    }
    if !local && is_internal(target) {
        return Err("refusing a redirect to a local network address");
    }
    Ok(())
}

/// Resolves hostnames with the system resolver and drops local network addresses.
#[derive(Debug)]
struct PublicResolver;

impl reqwest::dns::Resolve for PublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|address| !internal_ip(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(format!("{host} resolves only to local network addresses").into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether an address belongs to this computer, the local network or a reserved range
/// that must never be contacted on a document's behalf.
fn internal_ip(ip: IpAddr) -> bool {
    fn v4(ip: Ipv4Addr) -> bool {
        let [a, b, c, _] = ip.octets();
        ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_broadcast()
            || ip.is_multicast()
            // "This network", 0.0.0.0/8.
            || a == 0
            // Carrier-grade NAT, 100.64.0.0/10.
            || (a == 100 && (64..128).contains(&b))
            // IETF protocol assignments, 192.0.0.0/24.
            || (a == 192 && b == 0 && c == 0)
            // Benchmarking, 198.18.0.0/15.
            || (a == 198 && (b & 0xfe) == 18)
            // Reserved, 240.0.0.0/4.
            || a >= 240
    }
    fn v6(ip: Ipv6Addr) -> bool {
        let segments = ip.segments();
        let first = segments[0];
        let embedded = |high: u16, low: u16| {
            v4(Ipv4Addr::new(
                (high >> 8) as u8,
                high as u8,
                (low >> 8) as u8,
                low as u8,
            ))
        };
        ip.is_loopback()
            || ip.is_unspecified()
            || ip.is_multicast()
            // Unique local, fc00::/7.
            || (first & 0xfe00) == 0xfc00
            // Link-local fe80::/10 and the deprecated site-local fec0::/10.
            || (first & 0xffc0) == 0xfe80
            || (first & 0xffc0) == 0xfec0
            || ip.to_ipv4_mapped().is_some_and(v4)
            // IPv4-compatible ::a.b.c.d.
            || (segments[..6] == [0; 6] && embedded(segments[6], segments[7]))
            // NAT64, 64:ff9b::/96.
            || (segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && embedded(segments[6], segments[7]))
            // 6to4, 2002::/16, embeds an IPv4 address.
            || (first == 0x2002 && embedded(segments[1], segments[2]))
    }
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => v6(ip),
    }
}

fn is_internal(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => internal_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => internal_ip(ip.into()),
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.');
            domain.eq_ignore_ascii_case("localhost")
                || domain
                    .rsplit_once('.')
                    .is_some_and(|(_, top)| top.eq_ignore_ascii_case("localhost"))
        }
        None => true,
    }
}

/// Removing an offscreen image cancels its download instead of leaving detached work.
struct CancelOnDrop(tokio::task::JoinHandle<Result<Response<AsyncBody>>>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A recoverable network executor or TLS configuration failure.
#[derive(Debug, thiserror::Error)]
#[error("network client failed: {source:#}")]
pub struct NetworkError {
    #[source]
    source: anyhow::Error,
}
impl NetworkError {
    fn new(source: anyhow::Error) -> Self {
        Self { source }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn client() -> Arc<dyn HttpClient> {
        Arc::new(Client::with_local_network().unwrap())
    }
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[test]
    fn client_can_be_released_inside_another_async_executor() {
        let outer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        outer.block_on(async {
            let client = Client::new().unwrap();
            drop(client);
        });
    }

    #[test]
    fn redirects_cannot_downgrade_or_reach_the_local_network() {
        let url = |text: &str| url::Url::parse(text).unwrap();
        let public = url("https://example.com/a.png");
        for target in [
            "http://example.com/a.png",
            "https://127.0.0.1/a.png",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/a.png",
            "https://192.168.1.1/a.png",
            "https://[::1]/a.png",
            "https://[fd00::1]/a.png",
            "https://[::ffff:127.0.0.1]/a.png",
            "https://localhost/a.png",
            "https://printer.localhost/a.png",
            "https://0.1.2.3/a.png",
            "https://198.18.0.1/a.png",
            "https://224.0.0.1/a.png",
            "https://255.255.255.254/a.png",
            "https://[ff02::1]/a.png",
            "https://[fec0::1]/a.png",
            "https://[::127.0.0.1]/a.png",
            "https://[64:ff9b::a00:1]/a.png",
            "https://[2002:c0a8:101::1]/a.png",
        ] {
            assert!(
                redirect_allowed(&public, &url(target), false).is_err(),
                "{target}"
            );
        }
        assert!(redirect_allowed(&public, &url("https://cdn.example.net/a.png"), false).is_ok());
        assert!(redirect_allowed(&public, &url("https://[2606:4700::1]/a.png"), false).is_ok());
        let plain = url("http://example.com/a.png");
        assert!(redirect_allowed(&plain, &url("https://example.com/a.png"), false).is_ok());
        let local = url("http://127.0.0.1:8080/a.png");
        assert!(redirect_allowed(&local, &url("http://localhost:8080/b.png"), true).is_ok());
        assert!(redirect_allowed(&local, &url("http://localhost:8080/b.png"), false).is_err());
    }

    #[test]
    fn public_client_refuses_local_addresses_before_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let client: Arc<dyn HttpClient> = Arc::new(Client::new().unwrap());
        futures_lite::future::block_on(async {
            for url in [
                format!("http://{address}/a.png"),
                format!("http://localhost:{}/a.png", address.port()),
            ] {
                let error = client.get(&url, ().into(), true).await.err().expect(&url);
                assert!(
                    error.to_string().contains("local network"),
                    "{url}: {error:#}"
                );
            }
        });
        assert!(
            listener.accept().is_err(),
            "no connection may reach the server"
        );
    }

    #[test]
    fn resolver_drops_local_addresses() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let resolve = |host: &str| {
            use reqwest::dns::Resolve as _;
            runtime.block_on(PublicResolver.resolve(host.parse().unwrap()))
        };
        // `localhost` resolves through the system resolver to loopback only.
        let error = resolve("localhost").err().expect("loopback is refused");
        assert!(error.to_string().contains("local network"), "{error}");
    }

    #[test]
    fn follows_redirects_and_limits_downloads() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/redirect", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for response in [
                "HTTP/1.1 302 Found\r\nLocation: /image\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nPNG",
                "HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\nConnection: close\r\n\r\n",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).unwrap() > 0);
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let client = client();
        futures_lite::future::block_on(async {
            let mut response = client.get(&url, ().into(), true).await.unwrap();
            let mut bytes = Vec::new();
            response.body_mut().read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"PNG");
            assert!(
                client
                    .get(&url.replace("redirect", "large"), ().into(), true)
                    .await
                    .err()
                    .expect("oversized image must fail")
                    .to_string()
                    .contains("16 MiB")
            );
        });
        server.join().unwrap();
    }
}
