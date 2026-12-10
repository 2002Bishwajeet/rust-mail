use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use blitz_traits::net::{NetHandler, NetProvider, Request, Url};
use image::{ColorType, ImageDecoder as _, ImageReader};

const MAX_RESOURCE_BYTES: u64 = 10 * 1024 * 1024;
/// Bytes a page's remote images may take to decode, together, counted at their peak. A small
/// file can declare a huge image, and Blitz decodes whatever it is given.
const MAX_IMAGE_BYTES: u64 = 128 << 20;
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
    image_bytes_left: AtomicU64,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Fetch>,
    workers: usize,
    running: usize,
    failed: usize,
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
                image_bytes_left: AtomicU64::new(MAX_IMAGE_BYTES),
            }),
        }
    }

    pub(crate) fn in_flight(&self) -> usize {
        let queue = self.fetcher.queue();
        queue.waiting.len() + queue.running
    }

    /// Fetches that errored, plus the ones still unfinished.
    pub(crate) fn failed(&self) -> usize {
        let queue = self.fetcher.queue();
        queue.failed + queue.waiting.len() + queue.running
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

    fn fail(&self, fetch: Fetch, message: String) {
        fetch.handler.error(fetch.requested, message);
        let mut queue = self.queue();
        queue.running -= 1;
        queue.failed += 1;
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
                Ok(bytes) if !self.take_image_bytes(&bytes) => {
                    self.fail(fetch, "the image is too large".to_owned())
                }
                Ok(bytes) => {
                    fetch.handler.bytes(fetch.requested, bytes.into());
                    self.queue().running -= 1;
                }
                Err(error) => self.fail(fetch, error.to_string()),
            }
        }
    }

    /// Takes the peak memory decoding `bytes` needs out of the page's image budget, from the
    /// image's header; false when the budget doesn't cover it. Anything that isn't an image
    /// costs nothing.
    fn take_image_bytes(&self, bytes: &[u8]) -> bool {
        let Some(decoded) = decoding_peak(bytes) else {
            return true;
        };
        self.image_bytes_left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(decoded)
            })
            .is_ok()
    }

    fn next_fetch(&self) -> Option<Fetch> {
        let mut queue = self.queue();
        let fetch = queue.waiting.pop_front();
        if fetch.is_some() {
            queue.running += 1;
        } else {
            queue.workers -= 1;
        }
        fetch
    }
}

/// The bytes decoding an image holds at once: its pixels in the file's own colour type
/// (16 bits a channel for some PNGs) and, unless that is already RGBA8, the RGBA8 copy Blitz
/// makes from them.
fn decoding_peak(bytes: &[u8]) -> Option<u64> {
    let decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let (width, height) = decoder.dimensions();
    let rgba8 = u64::from(width) * u64::from(height) * 4;
    let native = decoder.total_bytes();
    Some(if decoder.color_type() == ColorType::Rgba8 {
        native
    } else {
        native.saturating_add(rgba8)
    })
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

    fn image_server(png: &[u8], delay: Duration) -> (String, Arc<Requests>) {
        let png = png.to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pixel.png", listener.local_addr().unwrap());
        let requests = Arc::new(Requests::default());
        let counts = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let counts = Arc::clone(&counts);
                let png = png.clone();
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
                        png.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&png);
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

    fn png_declaring(width: u32, height: u32, bit_depth: u8, colour_type: u8) -> Vec<u8> {
        let mut png = GREEN_PNG.to_vec();
        png[24] = bit_depth;
        png[25] = colour_type;
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        png
    }

    /// The CRC that closes each PNG chunk (ISO 3309, as in the PNG spec's annex D).
    fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
            })
        })
    }

    struct Ignored;

    impl NetHandler for Ignored {
        fn bytes(self: Box<Self>, _: String, _: Bytes) {}
    }

    struct Answers(Arc<Mutex<Vec<bool>>>);

    impl NetHandler for Answers {
        fn bytes(self: Box<Self>, _: String, _: Bytes) {
            self.0.lock().unwrap().push(true);
        }

        fn error(self: Box<Self>, _: String, _: String) {
            self.0.lock().unwrap().push(false);
        }
    }

    fn answers(png: &[u8], count: usize) -> Vec<bool> {
        let (url, _) = image_server(png, Duration::ZERO);
        let net = RemoteNet::new(&remote_images(count, &url).remote_resources);
        let answers = Arc::new(Mutex::new(Vec::new()));
        for index in 0..count {
            let request = Request::get(Url::parse(&format!("remote:{index}")).unwrap());
            net.fetch(0, request, Box::new(Answers(Arc::clone(&answers))));
        }
        let started = Instant::now();
        while net.in_flight() > 0 && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut answers = answers.lock().unwrap().clone();
        answers.sort_unstable_by(|a, b| b.cmp(a));
        answers
    }

    #[test]
    fn blocked_remote_content_is_not_fetched() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::ZERO);
        let page = render(&remote_images(1, &url), 100., 1., Remote::Blocked).unwrap();
        assert_eq!(
            (requests.served.load(Ordering::SeqCst), pixel(&page, 20, 20)),
            (0, [255, 255, 255])
        );
    }

    #[test]
    fn allowed_remote_images_are_fetched_and_painted() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::ZERO);
        let page = render(&remote_images(1, &url), 100., 1., Remote::Allowed).unwrap();
        assert_eq!(
            (
                requests.served.load(Ordering::SeqCst),
                pixel(&page, 20, 20),
                page.failed_remote
            ),
            (1, [0, 128, 0], 0)
        );
    }

    #[test]
    fn a_page_counts_the_remote_images_that_did_not_load() {
        let (url, _) = image_server(&png_declaring(20_000, 20_000, 8, 6), Duration::ZERO);
        let page = render(&remote_images(2, &url), 100., 1., Remote::Allowed).unwrap();
        assert_eq!(page.failed_remote, 2);
    }

    #[test]
    fn a_page_counts_an_unreachable_remote_image() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.png", closed.local_addr().unwrap());
        drop(closed);
        let page = render(&remote_images(1, &url), 100., 1., Remote::Allowed).unwrap();
        assert_eq!(page.failed_remote, 1);
    }

    #[test]
    fn a_blocked_page_has_no_failed_remote_content() {
        let page = render(
            &remote_images(1, "http://127.0.0.1:1/a.png"),
            100.,
            1.,
            Remote::Blocked,
        )
        .unwrap();
        assert_eq!(page.failed_remote, 0);
    }

    #[test]
    fn fetches_run_a_few_at_a_time() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::from_millis(50));
        render(&remote_images(12, &url), 100., 1., Remote::Allowed).unwrap();
        let peak = requests.peak.load(Ordering::SeqCst);
        assert_eq!(
            (requests.served.load(Ordering::SeqCst), peak <= WORKERS),
            (12, true),
            "{peak}"
        );
    }

    #[test]
    fn a_failed_fetch_is_never_counted_twice() {
        let (url, _) = image_server(&png_declaring(20_000, 20_000, 8, 6), Duration::ZERO);
        let count = 6;
        let net = RemoteNet::new(&remote_images(count, &url).remote_resources);
        for index in 0..count {
            let request = Request::get(Url::parse(&format!("remote:{index}")).unwrap());
            net.fetch(0, request, Box::new(Ignored));
        }
        let mut most = 0;
        while net.in_flight() > 0 {
            most = most.max(net.failed());
        }
        assert_eq!((most <= count, net.failed()), (true, count), "{most}");
    }

    #[test]
    fn waiting_fetches_are_dropped_with_the_provider() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::from_millis(100));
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
    fn an_image_that_decodes_past_the_budget_is_refused() {
        assert_eq!(answers(&png_declaring(20_000, 20_000, 8, 6), 1), [false]);
    }

    #[test]
    fn a_16_bit_png_is_charged_for_its_wide_pixels() {
        let rgba8 = png_declaring(4096, 4096, 8, 6);
        let rgba16 = png_declaring(4096, 4096, 16, 6);
        assert_eq!(
            (answers(&rgba8, 1), answers(&rgba16, 1)),
            (vec![true], vec![false])
        );
    }

    #[test]
    fn images_are_refused_once_the_budget_is_spent() {
        let half_the_budget = png_declaring(4096, 4096, 8, 6);
        assert_eq!(answers(&half_the_budget, 3), [true, true, false]);
    }

    #[test]
    fn a_page_with_an_image_past_the_budget_is_painted_without_it() {
        let (url, _) = image_server(&png_declaring(20_000, 20_000, 8, 6), Duration::ZERO);
        let page = render(&remote_images(1, &url), 100., 1., Remote::Allowed).unwrap();
        assert_eq!(pixel(&page, 20, 20), [255, 255, 255]);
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
