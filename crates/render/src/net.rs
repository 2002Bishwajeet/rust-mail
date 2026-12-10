use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use blitz_traits::net::{NetHandler, NetProvider, Request, Url};

const MAX_RESOURCE_BYTES: u64 = 10 * 1024 * 1024;
const WORKERS: usize = 4;

/// Fetches remote content once the user has allowed it. The sanitiser replaced every remote URL
/// with `remote:N`, an index into `urls`; plain http(s) URLs come from remote stylesheets.
/// At most [`WORKERS`] fetches run at once; the ones still waiting are dropped with the provider.
pub(crate) struct RemoteNet {
    urls: Vec<String>,
    fetcher: Arc<Fetcher>,
}

struct Fetcher {
    agent: ureq::Agent,
    queue: Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Fetch>,
    workers: usize,
}

struct Fetch {
    requested: String,
    url: String,
    handler: Box<dyn NetHandler>,
}

impl RemoteNet {
    pub(crate) fn new(urls: &[String]) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .build()
            .into();
        Self {
            urls: urls.to_vec(),
            fetcher: Arc::new(Fetcher {
                agent,
                queue: Mutex::default(),
            }),
        }
    }

    pub(crate) fn in_flight(&self) -> usize {
        let queue = self.fetcher.queue();
        queue.waiting.len() + queue.workers
    }

    fn resolve(&self, url: &Url) -> Option<String> {
        match url.scheme() {
            "remote" => {
                let url = self.urls.get(url.path().parse::<usize>().ok()?)?;
                // A network-path reference takes the scheme of its base (RFC 3986 §4.2); a
                // message has no base, so it gets the secure one.
                Some(match url.strip_prefix("//") {
                    Some(rest) => format!("https://{rest}"),
                    None => url.clone(),
                })
            }
            "http" | "https" => Some(url.to_string()),
            _ => None,
        }
    }
}

impl Drop for RemoteNet {
    fn drop(&mut self) {
        self.fetcher.queue().waiting.clear();
    }
}

impl Fetcher {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work(&self) {
        while let Some(fetch) = self.next_fetch() {
            let body = self.agent.get(&fetch.url).call().and_then(|mut response| {
                response
                    .body_mut()
                    .with_config()
                    .limit(MAX_RESOURCE_BYTES)
                    .read_to_vec()
            });
            match body {
                Ok(bytes) => fetch.handler.bytes(fetch.requested, bytes.into()),
                Err(error) => fetch.handler.error(fetch.requested, error.to_string()),
            }
        }
    }

    fn next_fetch(&self) -> Option<Fetch> {
        let mut queue = self.queue();
        let fetch = queue.waiting.pop_front();
        if fetch.is_none() {
            queue.workers -= 1;
        }
        fetch
    }
}

impl NetProvider for RemoteNet {
    /// Answers with the requested URL, not the fetched one: Blitz matches images to the nodes
    /// waiting for them by URL. Relative URLs inside a remote stylesheet therefore don't resolve.
    fn fetch(&self, _: usize, request: Request, handler: Box<dyn NetHandler>) {
        let requested = request.url.to_string();
        let Some(url) = self.resolve(&request.url) else {
            handler.error(requested, "not remote content".to_owned());
            return;
        };
        let mut queue = self.fetcher.queue();
        queue.waiting.push_back(Fetch {
            requested,
            url,
            handler,
        });
        if queue.workers < WORKERS {
            let fetcher = Arc::clone(&self.fetcher);
            if std::thread::Builder::new().spawn(move || fetcher.work()).is_ok() {
                queue.workers += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use blitz_traits::net::Bytes;
    use mail_mime::SanitizedHtml;

    use super::*;
    use crate::tests::pixel;
    use crate::{Remote, render};

    /// A 1×1 PNG of rgb(0, 128, 0).
    const GREEN_PNG: [u8; 69] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xde, 0x00,
        0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60, 0x68, 0x60, 0x00, 0x00, 0x01, 0x04,
        0x00, 0x81, 0x70, 0xf6, 0xc7, 0xa5, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60,
        0x82,
    ];

    #[derive(Default)]
    struct Requests {
        served: AtomicUsize,
        open: AtomicUsize,
        peak: AtomicUsize,
    }

    /// Serves `GREEN_PNG` on a local port, each request after `delay`; returns its URL.
    fn image_server(delay: Duration) -> (String, Arc<Requests>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pixel.png", listener.local_addr().unwrap());
        let requests = Arc::new(Requests::default());
        let counts = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let counts = Arc::clone(&counts);
                std::thread::spawn(move || {
                    let open = counts.open.fetch_add(1, Ordering::SeqCst) + 1;
                    counts.peak.fetch_max(open, Ordering::SeqCst);
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                        line.clear();
                    }
                    std::thread::sleep(delay);
                    counts.served.fetch_add(1, Ordering::SeqCst);
                    counts.open.fetch_sub(1, Ordering::SeqCst);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        GREEN_PNG.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&GREEN_PNG);
                });
            }
        });
        (url, requests)
    }

    fn remote_images(count: usize, url: &str) -> SanitizedHtml {
        let images: String = (0..count)
            .map(|index| {
                format!(r#"<img src="remote:{index}" width="40" height="40" style="display:block">"#)
            })
            .collect();
        SanitizedHtml {
            html: format!(r#"<body style="margin:0">{images}</body>"#),
            remote_resources: (0..count).map(|index| format!("{url}?{index}")).collect(),
        }
    }

    struct Ignored;

    impl NetHandler for Ignored {
        fn bytes(self: Box<Self>, _: String, _: Bytes) {}
    }

    #[test]
    fn blocked_remote_content_is_not_fetched() {
        let (url, requests) = image_server(Duration::ZERO);
        let page = render(&remote_images(1, &url), 100., 1., Remote::Blocked).unwrap();
        assert_eq!(
            (requests.served.load(Ordering::SeqCst), pixel(&page, 20, 20)),
            (0, [255, 255, 255])
        );
    }

    #[test]
    fn allowed_remote_images_are_fetched_and_painted() {
        let (url, requests) = image_server(Duration::ZERO);
        let page = render(&remote_images(1, &url), 100., 1., Remote::Allowed).unwrap();
        assert_eq!(
            (requests.served.load(Ordering::SeqCst), pixel(&page, 20, 20)),
            (1, [0, 128, 0])
        );
    }

    #[test]
    fn fetches_run_a_few_at_a_time() {
        let (url, requests) = image_server(Duration::from_millis(50));
        render(&remote_images(12, &url), 100., 1., Remote::Allowed).unwrap();
        let peak = requests.peak.load(Ordering::SeqCst);
        assert_eq!(
            (requests.served.load(Ordering::SeqCst), peak <= WORKERS),
            (12, true),
            "{peak}"
        );
    }

    #[test]
    fn waiting_fetches_are_dropped_with_the_provider() {
        let (url, requests) = image_server(Duration::from_millis(100));
        let fetches = 3 * WORKERS;
        let net = RemoteNet::new(&remote_images(fetches, &url).remote_resources);
        for index in 0..fetches {
            let request = Request::get(Url::parse(&format!("remote:{index}")).unwrap());
            net.fetch(0, request, Box::new(Ignored));
        }
        let fetcher = Arc::clone(&net.fetcher);
        drop(net);
        let started = Instant::now();
        while fetcher.queue().workers > 0 && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(requests.served.load(Ordering::SeqCst) <= WORKERS);
    }

    #[test]
    fn placeholders_resolve_to_their_remote_url() {
        let net = RemoteNet::new(&[
            "https://a.example/1.png".to_owned(),
            "//a.example/2.png".to_owned(),
        ]);
        let url = |s: &str| net.resolve(&Url::parse(s).unwrap());
        assert_eq!(
            (
                url("remote:0"),
                url("remote:1"),
                url("remote:2"),
                url("attachment:0")
            ),
            (
                Some("https://a.example/1.png".to_owned()),
                Some("https://a.example/2.png".to_owned()),
                None,
                None
            )
        );
    }
}
