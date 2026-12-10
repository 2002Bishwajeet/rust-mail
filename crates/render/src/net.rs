use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use blitz_traits::net::{NetHandler, NetProvider, Request, Url};

/// Largest remote resource fetched; bigger ones are dropped.
const MAX_RESOURCE_BYTES: u64 = 10 * 1024 * 1024;

/// Fetches remote content once the user has allowed it. The sanitiser replaced every remote URL
/// with `remote:N`, an index into `urls`; plain http(s) URLs come from remote stylesheets.
pub(crate) struct RemoteNet {
    urls: Vec<String>,
    agent: ureq::Agent,
    in_flight: Arc<AtomicUsize>,
}

impl RemoteNet {
    pub(crate) fn new(urls: &[String]) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .build()
            .into();
        Self {
            urls: urls.to_vec(),
            agent,
            in_flight: Arc::default(),
        }
    }

    /// Requests started and not yet handed to the document.
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    fn resolve(&self, url: &Url) -> Option<String> {
        match url.scheme() {
            "remote" => self.urls.get(url.path().parse::<usize>().ok()?).cloned(),
            "http" | "https" => Some(url.to_string()),
            _ => None,
        }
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
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let agent = self.agent.clone();
        let in_flight = Arc::clone(&self.in_flight);
        // ponytail: a thread per resource; a pool if newsletters with hundreds of images matter.
        std::thread::spawn(move || {
            let body = agent.get(&url).call().and_then(|mut response| {
                response
                    .body_mut()
                    .with_config()
                    .limit(MAX_RESOURCE_BYTES)
                    .read_to_vec()
            });
            match body {
                Ok(bytes) => handler.bytes(requested, bytes.into()),
                Err(error) => handler.error(requested, error.to_string()),
            }
            in_flight.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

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

    /// Serves `GREEN_PNG` on a local port; returns its URL and the count of requests served.
    fn image_server() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pixel.png", listener.local_addr().unwrap());
        let served = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&served);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                count.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    GREEN_PNG.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&GREEN_PNG);
            }
        });
        (url, served)
    }

    fn remote_image(url: &str) -> SanitizedHtml {
        SanitizedHtml {
            html: r#"<body style="margin:0"><img src="remote:0" width="40" height="40" style="display:block"></body>"#
                .to_owned(),
            remote_resources: vec![url.to_owned()],
        }
    }

    #[test]
    fn blocked_remote_content_is_not_fetched() {
        let (url, served) = image_server();
        let page = render(&remote_image(&url), 100., 1., Remote::Blocked).unwrap();
        assert_eq!(
            (served.load(Ordering::SeqCst), pixel(&page, 20, 20)),
            (0, [255, 255, 255])
        );
    }

    #[test]
    fn allowed_remote_images_are_fetched_and_painted() {
        let (url, served) = image_server();
        let page = render(&remote_image(&url), 100., 1., Remote::Allowed).unwrap();
        assert_eq!(
            (served.load(Ordering::SeqCst), pixel(&page, 20, 20)),
            (1, [0, 128, 0])
        );
    }

    #[test]
    fn placeholders_resolve_to_their_remote_url() {
        let net = RemoteNet::new(&["https://a.example/1.png".to_owned()]);
        let url = |s: &str| net.resolve(&Url::parse(s).unwrap());
        assert_eq!(
            (url("remote:0"), url("remote:1"), url("attachment:0")),
            (Some("https://a.example/1.png".to_owned()), None, None)
        );
    }
}
