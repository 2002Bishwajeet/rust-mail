use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use blitz_traits::net::{AbortSignal, Bytes, NetHandler, NetProvider, Request, Url};
use image::{ColorType, ImageDecoder as _, ImageReader};

use crate::FailedRemote;

const MAX_RESOURCE_BYTES: u64 = 10 * 1024 * 1024;
/// Requests a page may make, repeats of a URL included, and distinct URLs a message may request
/// across all its renders. A stylesheet's `@import`s and fonts count too, so chains of them,
/// even of one cached stylesheet importing itself, can't grow the queue without bound.
const MAX_REQUESTS: usize = 64;
/// Bytes a message may fetch across all its renders; they stay cached while it is shown.
const MAX_FETCHED_BYTES: u64 = 16 << 20;
/// Bytes a page's remote images may take to decode, together, counted at their peak. A small
/// file can declare a huge image, and Blitz decodes whatever it is given.
const MAX_IMAGE_BYTES: u64 = 128 << 20;
const WORKERS: usize = 4;

/// Fetches remote content once the user has allowed it. The sanitiser replaced every remote URL
/// with `remote:N`, an index into `urls`; plain http(s) URLs come from remote stylesheets.
/// At most [`WORKERS`] fetches run at once. Once the render's signal is aborted the ones still
/// waiting are dropped, even when their handlers hold this provider as Blitz's stylesheet
/// handlers do.
pub(crate) struct RemoteNet {
    urls: Vec<String>,
    fetcher: Arc<Fetcher>,
}

/// What a message fetched, kept for its later renders, and what it may still fetch.
pub(crate) struct Fetched {
    responses: Mutex<HashMap<String, Response>>,
    requested: Mutex<HashSet<String>>,
    bytes_left: AtomicU64,
}

type Response = Result<Bytes, Failure>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Unreachable,
    Refused,
    OverLimit,
}

impl Failure {
    fn message(self) -> String {
        match self {
            Self::Unreachable => "the server could not be reached",
            Self::Refused => "the server refused the request",
            Self::OverLimit => "over the message's limits on remote content",
        }
        .to_owned()
    }
}

struct Fetcher {
    agent: ureq::Agent,
    queue: Mutex<Queue>,
    aborted: AbortSignal,
    fetched: Arc<Fetched>,
    image_bytes_left: AtomicU64,
    /// Held while a handler parses what it fetched and while the document takes it in: both
    /// borrow the document's Stylo lock, an `AtomicRefCell` that panics on contention
    /// instead of waiting.
    styles: Mutex<()>,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Fetch>,
    workers: usize,
    running: usize,
    requests: usize,
    failed: FailedRemote,
}

struct Fetch {
    requested: String,
    url: String,
    handler: Box<dyn NetHandler>,
}

impl Default for Fetched {
    fn default() -> Self {
        Self {
            responses: Mutex::default(),
            requested: Mutex::default(),
            bytes_left: AtomicU64::new(MAX_FETCHED_BYTES),
        }
    }
}

impl Fetched {
    fn responses(&self) -> MutexGuard<'_, HashMap<String, Response>> {
        self.responses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `url` may be fetched: it was requested before, or the message may request
    /// another URL.
    fn take_request(&self, url: &str) -> bool {
        let mut requested = self.requested.lock().unwrap_or_else(PoisonError::into_inner);
        requested.contains(url) || (requested.len() < MAX_REQUESTS && requested.insert(url.to_owned()))
    }
}

impl FailedRemote {
    fn count(&mut self, failure: Failure) {
        match failure {
            Failure::Unreachable => self.unreachable += 1,
            Failure::Refused => self.refused += 1,
            Failure::OverLimit => self.over_limit += 1,
        }
    }
}

impl RemoteNet {
    pub(crate) fn new(urls: &[String], fetched: Arc<Fetched>, aborted: AbortSignal) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .build()
            .into();
        Self {
            urls: urls.to_vec(),
            fetcher: Arc::new(Fetcher {
                agent,
                queue: Mutex::default(),
                aborted,
                fetched,
                image_bytes_left: AtomicU64::new(MAX_IMAGE_BYTES),
                styles: Mutex::default(),
            }),
        }
    }

    /// Keeps the fetch handlers out of the document's styles until dropped.
    pub(crate) fn styles(&self) -> MutexGuard<'_, ()> {
        self.fetcher.styles()
    }

    pub(crate) fn in_flight(&self) -> usize {
        let queue = self.fetcher.queue();
        queue.waiting.len() + queue.running
    }

    /// Fetches that failed, with the ones still unfinished counted as unreachable.
    pub(crate) fn failed(&self) -> FailedRemote {
        let queue = self.fetcher.queue();
        FailedRemote {
            unreachable: queue.failed.unreachable + queue.waiting.len() + queue.running,
            ..queue.failed
        }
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

impl Fetcher {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn styles(&self) -> MutexGuard<'_, ()> {
        self.styles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail(&self, fetch: Fetch, failure: Failure) {
        fetch.handler.error(fetch.requested, failure.message());
        let mut queue = self.queue();
        queue.running -= 1;
        queue.failed.count(failure);
    }

    fn work(&self) {
        while let Some(fetch) = self.next_fetch() {
            let cached = self.fetched.responses().get(&fetch.url).cloned();
            let response = cached.unwrap_or_else(|| {
                let response = self.download(&fetch.url);
                self.fetched
                    .responses()
                    .insert(fetch.url.clone(), response.clone());
                response
            });
            match response {
                Ok(bytes) if !self.take_image_bytes(&bytes) => self.fail(fetch, Failure::OverLimit),
                Ok(bytes) => {
                    let styles = self.styles();
                    fetch.handler.bytes(fetch.requested, bytes);
                    drop(styles);
                    self.queue().running -= 1;
                }
                Err(failure) => self.fail(fetch, failure),
            }
        }
    }

    /// Fetches `url` within what is left of the message's byte budget.
    fn download(&self, url: &str) -> Response {
        let left = &self.fetched.bytes_left;
        let bytes = self
            .agent
            .get(url)
            .call()
            .and_then(|mut response| {
                response
                    .body_mut()
                    .with_config()
                    .limit(MAX_RESOURCE_BYTES.min(left.load(Ordering::SeqCst)))
                    .read_to_vec()
            })
            .map_err(|error| match error {
                ureq::Error::StatusCode(_) => Failure::Refused,
                ureq::Error::BodyExceedsLimit(_) => Failure::OverLimit,
                _ => Failure::Unreachable,
            })?;
        let size = bytes.len() as u64;
        left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(size))
            .map_err(|_| Failure::OverLimit)?;
        Ok(bytes.into())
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
        if self.aborted.aborted() {
            queue.waiting.clear();
        }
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
        queue.requests += 1;
        if queue.requests > MAX_REQUESTS || !self.fetcher.fetched.take_request(&url) {
            queue.failed.count(Failure::OverLimit);
            drop(queue);
            handler.error(requested, Failure::OverLimit.message());
            return;
        }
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
    use std::sync::Weak;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use blitz_traits::net::AbortController;
    use mail_mime::SanitizedHtml;

    use super::*;
    use crate::tests::pixel;
    use crate::{FailedRemote, Page, REMOTE_TIMEOUT, Remote, Session, render};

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
        let (origin, requests) = server(delay, move |_, _| png.clone());
        (format!("{origin}/pixel.png"), requests)
    }

    /// Serves `respond(origin, path)` to every request, `delay` after reading it.
    fn server(
        delay: Duration,
        respond: impl Fn(&str, &str) -> Vec<u8> + Send + Sync + 'static,
    ) -> (String, Arc<Requests>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Requests::default());
        let counts = Arc::clone(&requests);
        let respond = Arc::new(respond);
        let base = origin.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let counts = Arc::clone(&counts);
                let respond = Arc::clone(&respond);
                let origin = base.clone();
                std::thread::spawn(move || {
                    let open = counts.open.fetch_add(1, Ordering::SeqCst) + 1;
                    counts.peak.fetch_max(open, Ordering::SeqCst);
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    let _ = reader.read_line(&mut request_line);
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                        line.clear();
                    }
                    std::thread::sleep(delay);
                    let path = request_line.split(' ').nth(1).unwrap_or("/");
                    let body = respond(&origin, path);
                    counts.served.fetch_add(1, Ordering::SeqCst);
                    counts.open.fetch_sub(1, Ordering::SeqCst);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                });
            }
        });
        (origin, requests)
    }

    fn paint(html: &SanitizedHtml, width: f32, remote: Remote, session: &Session) -> Page {
        render(html, width, 1., remote, session)
            .expect("renders")
            .expect("not cancelled")
    }

    fn fetch_all(net: &RemoteNet, count: usize, handler: impl Fn() -> Box<dyn NetHandler>) {
        for index in 0..count {
            let request = Request::get(Url::parse(&format!("remote:{index}")).unwrap());
            net.fetch(0, request, handler());
        }
    }

    fn wait_until(done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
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

    /// Holds the provider, as Blitz's stylesheet handlers do to fetch `@import`s.
    struct HoldsProvider {
        _provider: Arc<RemoteNet>,
    }

    impl NetHandler for HoldsProvider {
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

    fn answers(body: &[u8], count: usize) -> Vec<bool> {
        let (url, _) = image_server(body, Duration::ZERO);
        let net = RemoteNet::new(
            &remote_images(count, &url).remote_resources,
            Arc::default(),
            AbortSignal::default(),
        );
        let answers = Arc::new(Mutex::new(Vec::new()));
        fetch_all(&net, count, || Box::new(Answers(Arc::clone(&answers))));
        wait_until(|| net.in_flight() == 0);
        let mut answers = answers.lock().unwrap().clone();
        answers.sort_unstable_by(|a, b| b.cmp(a));
        answers
    }

    #[test]
    fn blocked_remote_content_is_not_fetched() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::ZERO);
        let page = paint(
            &remote_images(1, &url),
            100.,
            Remote::Blocked,
            &Session::default(),
        );
        assert_eq!(
            (requests.served.load(Ordering::SeqCst), pixel(&page, 20, 20)),
            (0, [255, 255, 255])
        );
    }

    #[test]
    fn allowed_remote_images_are_fetched_and_painted() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::ZERO);
        let page = paint(
            &remote_images(1, &url),
            100.,
            Remote::Allowed,
            &Session::default(),
        );
        assert_eq!(
            (
                requests.served.load(Ordering::SeqCst),
                pixel(&page, 20, 20),
                page.failed_remote
            ),
            (1, [0, 128, 0], FailedRemote::default())
        );
    }

    #[test]
    fn a_page_counts_remote_images_over_the_limits() {
        let (url, _) = image_server(&png_declaring(20_000, 20_000, 8, 6), Duration::ZERO);
        let page = paint(
            &remote_images(2, &url),
            100.,
            Remote::Allowed,
            &Session::default(),
        );
        assert_eq!(
            page.failed_remote,
            FailedRemote {
                over_limit: 2,
                ..FailedRemote::default()
            }
        );
    }

    #[test]
    fn a_page_counts_remote_images_the_server_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.png", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut String::new());
                let _ = stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            }
        });
        let page = paint(
            &remote_images(1, &url),
            100.,
            Remote::Allowed,
            &Session::default(),
        );
        assert_eq!(
            page.failed_remote,
            FailedRemote {
                refused: 1,
                ..FailedRemote::default()
            }
        );
    }

    #[test]
    fn a_page_counts_an_unreachable_remote_image() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.png", closed.local_addr().unwrap());
        drop(closed);
        let page = paint(
            &remote_images(1, &url),
            100.,
            Remote::Allowed,
            &Session::default(),
        );
        assert_eq!(
            page.failed_remote,
            FailedRemote {
                unreachable: 1,
                ..FailedRemote::default()
            }
        );
    }

    #[test]
    fn a_blocked_page_has_no_failed_remote_content() {
        let page = paint(
            &remote_images(1, "http://127.0.0.1:1/a.png"),
            100.,
            Remote::Blocked,
            &Session::default(),
        );
        assert_eq!(page.failed_remote, FailedRemote::default());
    }

    #[test]
    fn fetches_run_a_few_at_a_time() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::from_millis(50));
        paint(
            &remote_images(12, &url),
            100.,
            Remote::Allowed,
            &Session::default(),
        );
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
        let net = RemoteNet::new(
            &remote_images(count, &url).remote_resources,
            Arc::default(),
            AbortSignal::default(),
        );
        fetch_all(&net, count, || Box::new(Answers(Arc::default())));
        let mut most = 0;
        while net.in_flight() > 0 {
            most = most.max(net.failed().total());
        }
        assert_eq!((most <= count, net.failed().total()), (true, count), "{most}");
    }

    #[test]
    fn aborting_drops_waiting_fetches_whose_handlers_hold_the_provider() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::from_millis(100));
        let fetches = 3 * WORKERS;
        let fetches_of_a_render = AbortController::default();
        let net = Arc::new(RemoteNet::new(
            &remote_images(fetches, &url).remote_resources,
            Arc::default(),
            fetches_of_a_render.signal.clone(),
        ));
        fetch_all(&net, fetches, || {
            Box::new(HoldsProvider {
                _provider: Arc::clone(&net),
            })
        });
        let provider: Weak<RemoteNet> = Arc::downgrade(&net);
        drop(net);
        fetches_of_a_render.abort();
        wait_until(|| provider.strong_count() == 0);
        assert_eq!(
            (
                provider.strong_count(),
                requests.served.load(Ordering::SeqCst) <= WORKERS
            ),
            (0, true)
        );
    }

    #[test]
    fn a_message_makes_a_capped_number_of_requests() {
        let answers = answers(&GREEN_PNG, MAX_REQUESTS + 5);
        assert_eq!(answers.iter().filter(|&&fetched| fetched).count(), MAX_REQUESTS);
    }

    #[test]
    fn urls_an_aborted_render_dropped_are_fetched_by_the_next() {
        let (url, _) = image_server(&GREEN_PNG, Duration::from_millis(50));
        let count = MAX_REQUESTS * 5 / 8;
        let urls = remote_images(count, &url).remote_resources;
        let fetched = Arc::<Fetched>::default();
        let aborted_render = AbortController::default();
        let first = RemoteNet::new(&urls, Arc::clone(&fetched), aborted_render.signal.clone());
        fetch_all(&first, count, || Box::new(Answers(Arc::default())));
        aborted_render.abort();
        wait_until(|| first.in_flight() == 0);
        let second = RemoteNet::new(&urls, fetched, AbortSignal::default());
        let answers = Arc::new(Mutex::new(Vec::new()));
        fetch_all(&second, count, || Box::new(Answers(Arc::clone(&answers))));
        wait_until(|| second.in_flight() == 0);
        assert_eq!(*answers.lock().unwrap(), vec![true; count]);
    }

    #[test]
    fn a_message_fetches_a_capped_number_of_bytes() {
        let three_eighths_of_the_cap = vec![0; (MAX_FETCHED_BYTES * 3 / 8) as usize];
        assert_eq!(answers(&three_eighths_of_the_cap, 3), [true, true, false]);
    }

    #[test]
    fn stylesheets_importing_two_more_stop_at_the_request_cap() {
        let (origin, requests) = server(Duration::ZERO, |origin, path| {
            let n: usize = path
                .trim_matches(|c: char| !c.is_ascii_digit())
                .parse()
                .unwrap_or(0);
            let (left, right) = (2 * n + 1, 2 * n + 2);
            format!(r#"@import url("{origin}/{left}.css"); @import url("{origin}/{right}.css");"#)
                .into_bytes()
        });
        let html = SanitizedHtml {
            html: r#"<html><head><link rel="stylesheet" href="remote:0"></head><body></body></html>"#
                .to_owned(),
            remote_resources: vec![format!("{origin}/0.css")],
        };
        paint(&html, 100., Remote::Allowed, &Session::default());
        std::thread::sleep(Duration::from_millis(200));
        let served = requests.served.load(Ordering::SeqCst);
        assert_eq!((served > 2, served <= MAX_REQUESTS), (true, true), "{served}");
    }

    #[test]
    fn a_stylesheet_importing_itself_ten_times_stops_at_the_request_cap() {
        let (origin, requests) = server(Duration::ZERO, |origin, _| {
            format!(r#"@import url("{origin}/a.css");"#)
                .repeat(10)
                .into_bytes()
        });
        let html = SanitizedHtml {
            html: r#"<html><head><link rel="stylesheet" href="remote:0"></head><body></body></html>"#
                .to_owned(),
            remote_resources: vec![format!("{origin}/a.css")],
        };
        let started = Instant::now();
        let page = paint(&html, 100., Remote::Allowed, &Session::default());
        let refused = page.failed_remote.over_limit;
        assert_eq!(
            (
                requests.served.load(Ordering::SeqCst),
                refused > 0 && refused <= 10 * MAX_REQUESTS,
                started.elapsed() < REMOTE_TIMEOUT / 2
            ),
            (1, true, true),
            "{refused}"
        );
    }

    #[test]
    fn a_session_lays_its_message_out_again_without_fetching_again() {
        let (url, requests) = image_server(&GREEN_PNG, Duration::ZERO);
        let html = remote_images(1, &url);
        let session = Session::default();
        let wide = paint(&html, 100., Remote::Allowed, &session);
        let narrow = paint(&html, 50., Remote::Allowed, &session);
        assert_eq!(
            (
                requests.served.load(Ordering::SeqCst),
                pixel(&wide, 20, 20),
                pixel(&narrow, 20, 20)
            ),
            (1, [0, 128, 0], [0, 128, 0])
        );
    }

    #[test]
    fn cancelling_stops_a_render_waiting_on_the_network() {
        let (url, _) = image_server(&GREEN_PNG, Duration::from_secs(6));
        let session = Session::default();
        let selection_changes = session.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            selection_changes.cancel();
        });
        let started = Instant::now();
        let page = render(&remote_images(1, &url), 100., 1., Remote::Allowed, &session);
        assert_eq!(
            (page, started.elapsed() < Duration::from_secs(3)),
            (Ok(None), true)
        );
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
        let page = paint(
            &remote_images(1, &url),
            100.,
            Remote::Allowed,
            &Session::default(),
        );
        assert_eq!(pixel(&page, 20, 20), [255, 255, 255]);
    }

    #[test]
    fn placeholders_resolve_to_their_remote_url() {
        let net = RemoteNet::new(
            &[
                "https://a.example/1.png".to_owned(),
                "//a.example/2.png".to_owned(),
            ],
            Arc::default(),
            AbortSignal::default(),
        );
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
