pub mod browser;
pub mod ffi;
pub mod net;
pub mod pages;
pub mod storage;

#[cfg(test)]
mod tests {
    use crate::ffi::SpacePageHandle;
    use crate::net::{
        connect_tcp_with_opener, decode_chunked, decode_image_sprite, normalize_omnibox_input,
        parse_http_response, prefetch_subresources, resolve_url_ref, sync_fetch,
        sync_fetch_with_kind, AsyncFetchRequest, FetchKind, FetchPool,
    };
    use crate::storage::BrowserStorage;
    use spui_ui::draw::{Canvas, Rect};
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "space_browser_{label}_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn test_storage_bookmarks_history_kv_and_cookies() {
        let dir = unique_temp_dir("storage");
        let mut st = BrowserStorage::load_from_dir(dir.clone());
        st.bookmarks.clear();
        st.history.clear();

        assert!(!st.is_bookmarked("https://example.org/docs"));
        assert!(st.toggle_bookmark("Example Docs", "https://example.org/docs"));
        assert!(st.is_bookmarked("https://example.org/docs"));

        st.record_history("https://example.org/docs/api", "API Guide");
        st.record_history("https://rust-lang.org", "Rust");

        let reloaded = BrowserStorage::load_from_dir(dir.clone());
        assert!(reloaded.is_bookmarked("https://example.org/docs"));
        let suggestions = reloaded.suggest_urls("example.org", 5);
        assert!(!suggestions.is_empty());
        assert!(suggestions[0].2, "bookmark suggestion should prioritize first");

        st.kv_set(false, "https://example.org", "theme", "spui-dark");
        st.kv_set(true, "https://example.org", "session_token", "abc123");
        assert_eq!(
            st.kv_get(false, "https://example.org", "theme").as_deref(),
            Some("spui-dark")
        );
        assert_eq!(st.kv_len(false, "https://example.org"), 1);
        assert_eq!(
            st.kv_key(false, "https://example.org", 0).as_deref(),
            Some("theme")
        );
        st.kv_remove(false, "https://example.org", "theme");
        assert_eq!(st.kv_len(false, "https://example.org"), 0);
        st.kv_clear(true, "https://example.org");
        assert_eq!(st.kv_len(true, "https://example.org"), 0);

        st.set_cookie_from_str(
            "https://app.example.org/sub/page",
            "sid=xyz42; Path=/sub; Domain=example.org",
        );
        assert_eq!(
            st.cookies_for_url("https://api.example.org/sub/data"),
            "sid=xyz42"
        );
        assert_eq!(st.cookies_for_url("https://api.example.org/other"), "");

        st.clear_history();
        assert!(st.history.is_empty());
        assert!(st.toggle_bookmark("Example Docs", "https://example.org/docs") == false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_net_urls_http_parser_and_builtin_pages() {
        assert_eq!(normalize_omnibox_input("example.com"), "https://example.com");
        assert_eq!(normalize_omnibox_input("http://127.0.0.1:8080/a"), "http://127.0.0.1:8080/a");
        assert!(normalize_omnibox_input("space os browser").starts_with("space://search?q="));
        assert_eq!(normalize_omnibox_input("space://js-lab"), "space://js-lab");

        assert_eq!(
            resolve_url_ref("https://example.org/dir/sub/page.html", "../img/a.png"),
            "https://example.org/dir/img/a.png"
        );
        assert_eq!(
            resolve_url_ref("https://example.org/dir/page.html", "/root.css"),
            "https://example.org/root.css"
        );

        let chunked = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(chunked), b"hello world");

        let raw_http = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
        let parsed = parse_http_response("https://example.org/test", raw_http, None);
        assert_eq!(parsed.status, 200);
        assert_eq!(parsed.headers.get("content-type").map(String::as_str), Some("text/plain"));
        assert_eq!(parsed.body, b"ok");

        let home = sync_fetch("GET", "space://home", &BTreeMap::new(), &[], None, true, false);
        assert_eq!(home.status, 200);
        let home_html = String::from_utf8_lossy(&home.body);
        assert!(home_html.contains("Space"));

        let data_resp = sync_fetch(
            "GET",
            "data:text/html;base64,PGgxPkhlbGxvPC9oMT4=",
            &BTreeMap::new(),
            &[],
            None,
            false,
            false,
        );
        assert_eq!(data_resp.status, 200);
        assert_eq!(data_resp.body, b"<h1>Hello</h1>");

        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'><rect width='16' height='16' fill='#ef4444'/></svg>";
        let spr = decode_image_sprite(svg, "test.svg").expect("decode SVG sprite");
        assert_eq!((spr.width, spr.height), (16, 16));

        // Real local TCP HTTP fetch verification
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nSPACE-NET",
                );
            }
        });
        let http_resp = sync_fetch(
            "GET",
            &format!("http://127.0.0.1:{}/ping", addr.port()),
            &BTreeMap::new(),
            &[],
            None,
            false,
            false,
        );
        let _ = srv.join();
        assert_eq!(http_resp.status, 200);
        assert_eq!(http_resp.body, b"SPACE-NET");
    }

    #[test]
    fn test_engine_dom_events_canvas_forms_and_storage() {
        let dir = unique_temp_dir("engine");
        let storage = Arc::new(Mutex::new(BrowserStorage::load_from_dir(dir.clone())));
        let pool = Arc::new(FetchPool::new(Arc::clone(&storage)));
        let mut page = SpacePageHandle::new(1, Arc::clone(&storage), Some(pool), 800, 600, false, false);

        let html = r#"<!DOCTYPE html>
<html>
<head>
<title>Engine Integration Test</title>
<style>
  body { margin: 0; font-family: sans-serif; }
  .row { display: flex; gap: 10px; }
  .box { width: 120px; height: 40px; background: #2563eb; border-radius: 6px; }
  .tall { height: 220px; background: #10b981; }
</style>
</head>
<body>
  <div id="parent">
    <h1 id="hdr">Initial</h1>
    <div class="row">
      <div class="box">A</div>
      <div class="box">B</div>
    </div>
    <canvas id="cv" width="100" height="60" style="display:block;width:100px;height:60px"></canvas>
    <img id="svgimg" src="data:image/svg+xml;utf8,%3Csvg xmlns='http://www.w3.org/2000/svg' width='20' height='20'%3E%3Crect width='20' height='20' fill='%2322c55e'/%3E%3C/svg%3E" style="display:block;width:20px;height:20px">
    <form id="f">
      <input id="inp" type="text" value="alpha" style="width:140px;height:28px">
      <textarea id="ta" style="width:140px;height:40px">notes</textarea>
      <select id="sel" style="width:120px;height:28px">
        <option value="one">One</option>
        <option value="two">Two</option>
      </select>
      <button id="btn" type="button" style="width:80px;height:28px">Go</button>
    </form>
    <a id="cancel_link" href="https://blocked.invalid/nope">Blocked</a>
    <a id="ok_link" href="sub/next.html">Next</a>
    <div id="mount"></div>
  </div>
  <script>
    window.__bubbled = 0;
    window.__timer_done = false;
    window.__micro_done = false;
    document.getElementById('parent').addEventListener('click', function() {
      window.__bubbled += 1;
    });
    document.getElementById('cancel_link').addEventListener('click', function(e) {
      e.preventDefault();
      window.__prevented = true;
    });

    var hdr = document.getElementById('hdr');
    hdr.textContent = 'Updated Heading';
    hdr.classList.add('active');
    hdr.style.color = '#1e293b';

    var node = document.createElement('div');
    node.className = 'tall';
    node.innerHTML = '<p>Dynamic child content needle_xyz</p>';
    document.getElementById('mount').appendChild(node);

    localStorage.setItem('browser_test_key', 'ok_local');
    sessionStorage.setItem('session_test_key', 'ok_session');
    document.cookie = 'mode=test_cookie; Path=/';

    var ctx = document.getElementById('cv').getContext('2d');
    ctx.fillStyle = '#ef4444';
    ctx.fillRect(0, 0, 100, 60);

    Promise.resolve('Micro').then(function(v) {
      window.__micro_done = (v === 'Micro');
    });
    setTimeout(function() {
      window.__timer_done = true;
    }, 5);
  </script>
</body>
</html>"#;

        page.load_html(html, "https://example.org/index.html", None);
        assert_eq!(page.host().title, "Engine Integration Test");
        let dh = page.doc_height();
        let dom_dbg = page.dump_dom();
        let logs_dbg: Vec<String> = page.host().console_logs.iter().map(|c| c.message.clone()).collect();
        assert!(
            dh > 260,
            "doc_height={dh} logs={logs_dbg:?} dom=\n{dom_dbg}"
        );
        assert_eq!(
            page.eval("document.getElementById('hdr').textContent + '|' + document.querySelectorAll('.box').length", None),
            "Updated Heading|2"
        );
        assert_eq!(
            page.eval("document.getElementById('hdr').classList.contains('active')", None),
            "true"
        );
        assert_eq!(
            page.eval("localStorage.getItem('browser_test_key') + '|' + sessionStorage.getItem('session_test_key')", None),
            "ok_local|ok_session"
        );
        assert!(page.eval("document.cookie", None).contains("mode=test_cookie"));

        // Tick timers + promises
        thread::sleep(Duration::from_millis(12));
        for _ in 0..4 {
            page.tick(None);
        }
        assert_eq!(page.eval("window.__timer_done + '|' + window.__micro_done", None), "true|true");

        // Offscreen Canvas2D + SVG draw test
        let mut offscreen = Canvas::new(800, 600, 0xffffff);
        page.draw(&mut offscreen, None, Rect::new(0, 0, 800, 600), 0, 0);
        assert!(
            offscreen.pixels().iter().any(|&px| px == 0xef4444),
            "Canvas2D red fillRect pixels must draw onto offscreen SPUI canvas"
        );
        assert!(
            offscreen.pixels().iter().any(|&px| px == 0x22c55e),
            "SVG image pixels must draw onto offscreen SPUI canvas"
        );

        // Find-in-Page + DOM Dump
        let (matches, y_opt) = page.find_text("needle_xyz", 0);
        assert_eq!(matches, 1);
        assert!(y_opt.is_some());
        let dom_summary = page.dump_dom();
        assert!(dom_summary.contains("body") && dom_summary.contains("canvas"));

        // Form controls & select option
        assert_eq!(page.eval("document.getElementById('inp').value + '|' + document.getElementById('ta').value", None), "alpha|notes");
        let sel_coords = page.eval("var r = document.getElementById('sel').getBoundingClientRect(); Math.round(r.left + 8) + ',' + Math.round(r.top + 8)", None);
        let parts: Vec<i32> = sel_coords.split(',').filter_map(|s| s.parse().ok()).collect();
        page.mouse_down(parts[0], parts[1], 0, 0, 1, None);
        page.mouse_up(parts[0], parts[1], 0, 0, 1, None);
        let popup = page.host().pending_select_popup.clone().expect("<select> click must open popup");
        assert_eq!(popup.items, vec!["One", "Two"]);
        page.select_option(popup.node_id, 1, None);
        assert_eq!(page.eval("document.getElementById('sel').value", None), "two");

        // Event bubbling & preventDefault on <a> vs permitted <a> navigation
        let blk = page.eval("var r = document.getElementById('cancel_link').getBoundingClientRect(); Math.round(r.left + 5) + ',' + Math.round(r.top + 5)", None);
        let bp: Vec<i32> = blk.split(',').filter_map(|s| s.parse().ok()).collect();
        page.mouse_down(bp[0], bp[1], 0, 0, 1, None);
        page.mouse_up(bp[0], bp[1], 0, 0, 1, None);
        assert_eq!(page.eval("window.__prevented && window.__bubbled > 0", None), "true");
        assert!(page.host().pending_navigations.is_empty(), "preventDefault must block navigation");

        let ok = page.eval("var r = document.getElementById('ok_link').getBoundingClientRect(); Math.round(r.left + 5) + ',' + Math.round(r.top + 5)", None);
        let op: Vec<i32> = ok.split(',').filter_map(|s| s.parse().ok()).collect();
        page.mouse_down(op[0], op[1], 0, 0, 1, None);
        page.mouse_up(op[0], op[1], 0, 0, 1, None);
        assert_eq!(
            page.host().pending_navigations.last().map(|(u, _)| u.as_str()),
            Some("https://example.org/sub/next.html")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_engine_watchdog_aborts_infinite_loop() {
        let dir = unique_temp_dir("watchdog");
        let storage = Arc::new(Mutex::new(BrowserStorage::load_from_dir(dir.clone())));
        let mut page = SpacePageHandle::new(2, storage, None, 640, 480, false, false);
        page.load_html("<!DOCTYPE html><html><body><p>Watchdog</p></body></html>", "about:blank", None);

        let t0 = Instant::now();
        let res = page.eval("while (true) {}", None);
        let elapsed = t0.elapsed();
        assert!(res.starts_with("Error:"), "infinite loop must throw interrupted error, got: {res}");
        assert!(elapsed < Duration::from_secs(5), "watchdog took too long: {elapsed:?}");
        assert_eq!(page.eval("40 + 2", None), "42");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ipv4_priority_never_masked_by_ipv6_eprototype() {
        let addrs = vec![
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1)), 443),
        ];
        let mut seen = Vec::new();
        let err = connect_tcp_with_opener(addrs, Duration::from_secs(3), |addr, _| {
            seen.push(*addr);
            if addr.is_ipv6() {
                Err(std::io::Error::from_raw_os_error(libc::EPROTOTYPE))
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "ipv4 connect timed out",
                ))
            }
        })
        .expect_err("must fail with IPv4 timeout");
        assert_eq!(seen.len(), 1);
        assert!(seen[0].is_ipv4());
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        let v6_only = vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443)];
        let err_v6 = connect_tcp_with_opener(v6_only, Duration::from_secs(2), |_, _| {
            Err(std::io::Error::from_raw_os_error(libc::EPROTOTYPE))
        })
        .expect_err("v6-only EPROTOTYPE should map to clear message");
        assert_ne!(err_v6.raw_os_error(), Some(libc::EPROTOTYPE));
        assert!(err_v6.to_string().contains("IPv6"));
    }

    #[test]
    fn test_fetch_pool_priority_cancellation_and_subresource_cache() {
        let dir = unique_temp_dir("pool_cache");
        let storage = Arc::new(Mutex::new(BrowserStorage::load_from_dir(dir.clone())));
        let pool = Arc::new(FetchPool::new(Arc::clone(&storage)));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_srv = Arc::clone(&hits);
        let stop_srv = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else { break };
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/stale") {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nstale",
                    );
                } else if first_line.contains("/nav") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nNAV",
                    );
                } else if first_line.contains("/asset1.js") || first_line.contains("/asset2.js") {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvar ok=1;",
                    );
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let g1 = pool.begin_navigation(1);
        for i in 0..3 {
            pool.enqueue(AsyncFetchRequest {
                tab_id: 1,
                nav_gen: g1,
                req_id: 100 + i,
                is_navigation: false,
                is_image: true,
                method: String::from("GET"),
                url: format!("http://127.0.0.1:{}/stale?i={i}", addr.port()),
                headers: BTreeMap::new(),
                body: Vec::new(),
            });
        }
        // New navigation cancels queued stale subresources from g1 and runs with nav priority.
        let g2 = pool.begin_navigation(1);
        assert!(g2 > g1);
        pool.enqueue(AsyncFetchRequest {
            tab_id: 1,
            nav_gen: g2,
            req_id: 200,
            is_navigation: true,
            is_image: false,
            method: String::from("GET"),
            url: format!("http://127.0.0.1:{}/nav", addr.port()),
            headers: BTreeMap::new(),
            body: Vec::new(),
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_nav = false;
        while Instant::now() < deadline && !got_nav {
            for item in pool.drain_completed() {
                if item.req_id == 200 {
                    assert_eq!(item.response.status, 200);
                    assert_eq!(item.response.body, b"NAV");
                    got_nav = true;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(got_nav, "prioritized navigation request must complete quickly");

        let hits_before_cache = hits.load(Ordering::SeqCst);
        let a1 = format!("http://127.0.0.1:{}/asset1.js", addr.port());
        let a2 = format!("http://127.0.0.1:{}/asset2.js", addr.port());
        prefetch_subresources(&[a1.clone(), a2.clone()], Some(&storage), false, false);
        assert_eq!(hits.load(Ordering::SeqCst), hits_before_cache + 2);

        // Subsequent subresource fetches should hit in-memory cache with 0 new TCP hits.
        let r1 = sync_fetch_with_kind(
            "GET",
            &a1,
            &BTreeMap::new(),
            &[],
            Some(&storage),
            false,
            false,
            FetchKind::Subresource,
        );
        let r2 = sync_fetch_with_kind(
            "GET",
            &a2,
            &BTreeMap::new(),
            &[],
            Some(&storage),
            false,
            false,
            FetchKind::Subresource,
        );
        assert_eq!(r1.body, b"var ok=1;");
        assert_eq!(r2.body, b"var ok=1;");
        assert_eq!(hits.load(Ordering::SeqCst), hits_before_cache + 2);

        // Verify bodyless 204 returns immediately without timing out.
        let r204 = sync_fetch_with_kind(
            "GET",
            &format!("http://127.0.0.1:{}/empty204", addr.port()),
            &BTreeMap::new(),
            &[],
            Some(&storage),
            false,
            false,
            FetchKind::Subresource,
        );
        assert_eq!(r204.status, 204);

        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn save_canvas_png(canvas: &Canvas, path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::File::create(path).expect("create screenshot png");
        let w = std::io::BufWriter::new(file);
        let mut enc = png::Encoder::new(w, canvas.width as u32, canvas.height as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("write png header");
        let mut rgb = Vec::with_capacity(canvas.width * canvas.height * 3);
        for &px in canvas.pixels() {
            rgb.push(((px >> 16) & 0xFF) as u8);
            rgb.push(((px >> 8) & 0xFF) as u8);
            rgb.push((px & 0xFF) as u8);
        }
        writer.write_image_data(&rgb).expect("write png image data");
    }

    fn screenshot_path(name: &str) -> Option<PathBuf> {
        std::env::var("SPACE_SCREENSHOT_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|dir| PathBuf::from(dir).join(name))
    }

    fn load_test_text() -> Option<spui_ui::text::TextRenderer> {
        spui_ui::text::TextRenderer::load().ok()
    }

    fn pump_page_async(
        page: &mut SpacePageHandle,
        pool: &FetchPool,
        mut text: Option<&mut spui_ui::text::TextRenderer>,
        max_wait: Duration,
    ) {
        let deadline = Instant::now() + max_wait;
        let mut idle_ticks = 0u32;
        while Instant::now() < deadline {
            let mut progressed = false;
            for item in pool.drain_completed() {
                page.resolve_fetch_or_image(
                    item.req_id,
                    item.is_image,
                    &item.response,
                    text.as_deref_mut(),
                );
                progressed = true;
            }
            if page.tick(text.as_deref_mut()) {
                progressed = true;
            }
            if progressed {
                idle_ticks = 0;
            } else {
                idle_ticks += 1;
                if idle_ticks >= 12 {
                    break;
                }
                thread::sleep(Duration::from_millis(12));
            }
        }
        page.relayout(false, text);
    }

    fn click_selector(
        page: &mut SpacePageHandle,
        selector: &str,
        mut text: Option<&mut spui_ui::text::TextRenderer>,
    ) {
        let expr = format!(
            "(function(){{ var el = document.querySelector({selector:?}); if (!el) return ''; var r = el.getBoundingClientRect(); return Math.round(r.left + Math.max(4, r.width/2)) + ',' + Math.round(r.top + Math.max(4, r.height/2)); }})()"
        );
        let coords = page.eval(&expr, text.as_deref_mut());
        let pts: Vec<i32> = coords.split(',').filter_map(|s| s.parse().ok()).collect();
        assert_eq!(
            pts.len(),
            2,
            "selector {selector} not found or has no rect (got '{coords}')"
        );
        page.mouse_down(pts[0], pts[1], 0, 0, 1, text.as_deref_mut());
        page.mouse_up(pts[0], pts[1], 0, 0, 1, text.as_deref_mut());
    }

    fn type_text(
        page: &mut SpacePageHandle,
        s: &str,
        mut text: Option<&mut spui_ui::text::TextRenderer>,
    ) {
        for ch in s.chars() {
            let mut buf = [0u8; 4];
            let sub = ch.encode_utf8(&mut buf);
            page.key_down(ch as i32, sub, 0, text.as_deref_mut());
        }
    }

    #[test]
    fn test_modern_css_svg_details_dialog_and_scroll_perf() {
        let dir = unique_temp_dir("modern_css_svg");
        let storage = Arc::new(Mutex::new(BrowserStorage::load_from_dir(dir.clone())));
        let mut text = load_test_text();
        let mut page = SpacePageHandle::new(10, storage, None, 900, 640, false, false);

        let html = r##"<!DOCTYPE html>
<html>
<head>
<style>
  body { margin: 0; background: #faf9f5; color: #141413; font-family: sans-serif; }
  .sticky-hdr { position: sticky; top: 0; height: 48px; background: #ffffff; border-bottom: 1px solid #e5e4df; display: flex; align-items: center; padding-inline: 24px; gap: 12px; }
  .brand-mark { width: 28px; height: 28px; display: inline-block; }
  .brand-mark .m1 { fill: #d97757; }
  .brand-mark .m2 { fill: #6a9bcc; }
  .brand-mark .m3 { fill: #788c5d; }
  .icon { width: 20px; height: 20px; fill: none; stroke: #2563eb; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; }
  .wrap { max-width: 600px; margin-inline: auto; padding-block: 16px; }
  .grad-text {
    font-size: 28px; font-weight: 700;
    background-image: linear-gradient(90deg, #d97757, #2563eb);
    -webkit-background-clip: text; background-clip: text;
    color: transparent;
  }
  .ring-card {
    position: relative; width: 160px; height: 60px; background: #ffffff;
    border-radius: 10px;
  }
  .ring-card::before {
    content: ""; position: absolute; inset: 0; padding: 2px; border-radius: 10px;
    background: linear-gradient(135deg, #d97757, #6a9bcc);
    -webkit-mask: linear-gradient(#000 0 0) content-box, linear-gradient(#000 0 0);
    mask: linear-gradient(#000 0 0) content-box, linear-gradient(#000 0 0);
    -webkit-mask-composite: xor; mask-composite: exclude;
    pointer-events: none;
  }
  .mixed {
    width: 80px; height: 24px;
    background: color-mix(in srgb, #2563eb 50%, #ffffff);
    box-shadow: 0 4px 12px rgba(20, 20, 19, 0.16);
  }
  .ghost-cover { position: relative; width: 140px; height: 36px; }
  .ghost-cover button { width: 140px; height: 36px; }
  .ghost-overlay { position: absolute; inset: 0; background: #ef4444; opacity: 0; pointer-events: none; }
</style>
</head>
<body>
  <svg class="sprite" aria-hidden="true">
    <symbol id="i-ok" viewBox="0 0 24 24"><path d="M4 12l5 5L20 6"/></symbol>
  </svg>
  <header class="sticky-hdr">
    <svg class="brand-mark" viewBox="0 0 28 28">
      <rect class="m1" x="3" y="4" width="22" height="6" rx="2"/>
      <rect class="m2" x="3" y="11" width="22" height="6" rx="2"/>
      <rect class="m3" x="3" y="18" width="22" height="6" rx="2"/>
    </svg>
    <svg class="icon" id="use-svg"><use href="#i-ok"/></svg>
    <span>Header</span>
  </header>
  <main class="wrap">
    <h1 class="grad-text" id="gtxt">Gradient Headline</h1>
    <div class="ring-card" id="rcard"></div>
    <div class="mixed" id="mbox"></div>
    <div class="ghost-cover">
      <button id="under-btn" type="button">Click Through</button>
      <div class="ghost-overlay"></div>
    </div>
    <details id="det">
      <summary id="sum">More Info</summary>
      <p id="det-body">Hidden Until Opened</p>
    </details>
    <dialog id="dlg"><p>Modal Content</p></dialog>
  </main>
  <script>
    window.__underClicked = 0;
    document.getElementById('under-btn').addEventListener('click', function() {
      window.__underClicked += 1;
    });
    window.__reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  </script>
</body>
</html>"##;

        page.load_html(html, "https://test.local/modern", text.as_mut());
        assert_eq!(page.eval("window.__reducedMotion", text.as_mut()), "true");
        assert!(page.has_viewport_fixed(), "sticky header must be detected as viewport-fixed");

        // Margin-inline: auto should center .wrap inside 900px viewport (~150px left)
        let wrap_left: f32 = page
            .eval("document.querySelector('.wrap').getBoundingClientRect().left", text.as_mut())
            .parse()
            .unwrap_or(0.0);
        assert!(wrap_left > 120.0 && wrap_left < 180.0, "expected centered .wrap, got left={wrap_left}");

        // Render and verify SVG, color-mix, mask-composite ring, and opacity:0 suppression
        let mut canvas = Canvas::new(900, 640, 0xfaf9f5);
        page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 900, 640), 0, 0);

        // Brand SVG .m1 (#d97757) and .m2 (#6a9bcc) must rasterize crisp non-bg pixels
        let has_m1 = canvas.pixels().iter().any(|&px| {
            let r = ((px >> 16) & 0xFF) as i32;
            let g = ((px >> 8) & 0xFF) as i32;
            let b = (px & 0xFF) as i32;
            (r - 0xd9).abs() <= 14 && (g - 0x77).abs() <= 14 && (b - 0x57).abs() <= 14
        });
        assert!(has_m1, "inline SVG .brand-mark .m1 (#d97757) must rasterize via resvg");

        let has_use_stroke = canvas.pixels().iter().any(|&px| {
            let r = ((px >> 16) & 0xFF) as i32;
            let g = ((px >> 8) & 0xFF) as i32;
            let b = (px & 0xFF) as i32;
            (r - 0x25).abs() <= 24 && (g - 0x63).abs() <= 24 && (b - 0xeb).abs() <= 24
        });
        assert!(has_use_stroke, "<svg><use href='#i-ok'/></svg> stroke (#2563eb) must rasterize");

        // opacity: 0 red overlay (#ef4444) must NOT paint any pure red pixels
        assert!(
            !canvas.pixels().iter().any(|&px| (px & 0x00ff_ffff) == 0xef4444),
            "opacity:0 overlay must not paint"
        );

        // mask-composite: exclude ring card interior center must remain white (#ffffff)
        let rc: Vec<i32> = page
            .eval("var r=document.getElementById('rcard').getBoundingClientRect(); Math.round(r.left+r.width/2)+','+Math.round(r.top+r.height/2)", text.as_mut())
            .split(',')
            .filter_map(|s| s.parse().ok())
            .collect();
        assert_eq!(rc.len(), 2);
        let center_px = canvas.pixels()[(rc[1] as usize) * 900 + (rc[0] as usize)] & 0x00ff_ffff;
        assert_eq!(center_px, 0xffffff, "mask-composite: exclude must NOT flood card interior");

        // pointer-events: none overlay lets click hit underlying button
        click_selector(&mut page, "#under-btn", text.as_mut());
        assert_eq!(page.eval("window.__underClicked", text.as_mut()), "1");

        // <details>/<summary> click toggle
        assert_eq!(page.eval("document.getElementById('det').open", text.as_mut()), "false");
        click_selector(&mut page, "#sum", text.as_mut());
        assert_eq!(page.eval("document.getElementById('det').open", text.as_mut()), "true");

        // <dialog> showModal + Escape close
        page.eval("document.getElementById('dlg').showModal()", text.as_mut());
        assert_eq!(page.eval("document.getElementById('dlg').open", text.as_mut()), "true");
        page.key_down(0xff1b, "", 0, text.as_mut());
        assert_eq!(page.eval("document.getElementById('dlg').open", text.as_mut()), "false");

        if let Some(path) = screenshot_path("test_modern_css_svg.png") {
            save_canvas_png(&canvas, &path);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_goutoustdio_full_login_2fa_account_cookie_and_keepalive() {
        let dir = unique_temp_dir("goutou_e2e");
        let storage = Arc::new(Mutex::new(BrowserStorage::load_from_dir(dir.clone())));
        let pool = Arc::new(FetchPool::new(Arc::clone(&storage)));
        let mut text = load_test_text();

        let fixture_dir = std::env::var("GOUTOUSTDIO_FIXTURE_DIR")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.join("login").exists() && p.join("css__style.css").exists());

        // Start a real HTTP/1.1 Keep-Alive local server implementing goutoustdio.top routes & auth API
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind goutou e2e server");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let tcp_conns = Arc::new(AtomicUsize::new(0));
        let http_reqs = Arc::new(AtomicUsize::new(0));
        let last_login_body = Arc::new(Mutex::new(String::new()));
        let logged_in_sid = Arc::new(Mutex::new(Option::<String>::None));

        let stop_srv = Arc::clone(&stop);
        let tcp_srv = Arc::clone(&tcp_conns);
        let req_srv = Arc::clone(&http_reqs);
        let login_body_srv = Arc::clone(&last_login_body);
        let sid_srv = Arc::clone(&logged_in_sid);
        let fix_srv = fixture_dir.clone();

        let srv = thread::spawn(move || {
            fn load_fixture(dir: &Option<PathBuf>, filename: &str) -> Option<Vec<u8>> {
                dir.as_ref().and_then(|d| std::fs::read(d.join(filename)).ok())
            }
            while !stop_srv.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else { break };
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                tcp_srv.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));

                let stop_c = Arc::clone(&stop_srv);
                let req_c = Arc::clone(&req_srv);
                let login_c = Arc::clone(&login_body_srv);
                let sid_c = Arc::clone(&sid_srv);
                let fix_c = fix_srv.clone();

                thread::spawn(move || {
                    let mut buf = Vec::<u8>::new();
                    let mut tmp = [0u8; 4096];
                    while !stop_c.load(Ordering::Acquire) {
                        // Read until full HTTP request headers + Content-Length body
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let Some(h_end) = header_end else { break };
                        let header_str = String::from_utf8_lossy(&buf[..h_end]).into_owned();
                        let mut content_len = 0usize;
                        let mut cookie_hdr = String::new();
                        let mut close_req = false;
                        for line in header_str.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                let kl = k.trim().to_ascii_lowercase();
                                if kl == "content-length" {
                                    content_len = v.trim().parse().unwrap_or(0);
                                } else if kl == "cookie" {
                                    cookie_hdr = v.trim().to_string();
                                } else if kl == "connection" && v.to_ascii_lowercase().contains("close") {
                                    close_req = true;
                                }
                            }
                        }
                        while buf.len() < h_end + content_len {
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        }
                        if buf.len() < h_end + content_len {
                            break;
                        }
                        let req_body = String::from_utf8_lossy(&buf[h_end..h_end + content_len]).into_owned();
                        buf.drain(..h_end + content_len);
                        req_c.fetch_add(1, Ordering::SeqCst);

                        let first = header_str.lines().next().unwrap_or("GET / HTTP/1.1");
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let raw_path = parts.next().unwrap_or("/");
                        let path = raw_path.split('?').next().unwrap_or("/");

                        let has_valid_cookie = {
                            let guard = sid_c.lock().unwrap();
                            guard.as_ref().is_some_and(|tok| cookie_hdr.contains(&format!("sid={tok}")))
                        };

                        let (status, ct, extra_hdrs, body): (&str, &str, String, Vec<u8>) = match (method, path) {
                            ("GET", "/css/tokens.css") => (
                                "200 OK",
                                "text/css; charset=utf-8",
                                String::new(),
                                load_fixture(&fix_c, "css__tokens.css").unwrap_or_else(|| {
                                    b":root{--bg:#faf9f5;--surface:#fff;--fg:#141413;--accent:#d97757;--border:#e5e4df;}".to_vec()
                                }),
                            ),
                            ("GET", "/css/style.css") => (
                                "200 OK",
                                "text/css; charset=utf-8",
                                String::new(),
                                load_fixture(&fix_c, "css__style.css").unwrap_or_else(|| {
                                    b"body{margin:0;background:var(--bg);color:var(--fg);font-family:sans-serif;}.site-header{background:var(--surface);border-bottom:1px solid var(--border);padding:12px 24px;}.header-inner{display:flex;align-items:center;justify-content:space-between;max-width:1100px;margin-inline:auto;}.site-nav ul{display:flex;gap:16px;list-style:none;margin:0;padding:0;}.avatar{display:inline-flex;width:24px;height:24px;border-radius:50%;background:hsl(var(--h,20),65%,55%);color:#fff;align-items:center;justify-content:center;}".to_vec()
                                }),
                            ),
                            ("GET", "/css/auth.css") => (
                                "200 OK",
                                "text/css; charset=utf-8",
                                String::new(),
                                load_fixture(&fix_c, "css__auth.css").unwrap_or_else(|| {
                                    b".auth-wrap{padding:48px 16px;}.auth-shell{max-width:380px;margin-inline:auto;}.auth-box{background:var(--surface);border:1px solid var(--border);border-radius:12px;padding:24px;}.field{margin-bottom:14px;}.field label{display:block;margin-bottom:4px;}.field input{width:100%;height:36px;}.btn{height:38px;padding:0 16px;border-radius:8px;}.btn-primary{background:var(--accent);color:#fff;}.btn-block{width:100%;}.flash-error{background:#fee2e2;color:#991b1b;padding:10px 12px;border-radius:8px;margin-bottom:12px;}.settings-layout{display:flex;gap:24px;max-width:1000px;margin:24px auto;}.navlist{width:220px;display:flex;flex-direction:column;gap:6px;}.settings-main{flex:1;}".to_vec()
                                }),
                            ),
                            ("GET", "/js/theme-init.js") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                load_fixture(&fix_c, "js__theme-init.js").unwrap_or_else(|| b"".to_vec()),
                            ),
                            ("GET", "/js/nav-config.js") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                load_fixture(&fix_c, "js__nav-config.js").unwrap_or_else(|| {
                                    "(function(){var nav=document.getElementById('site-nav');if(!nav)return;var ul=document.createElement('ul');['PySpOS','SpaceOS 9','下载'].forEach(function(t){var li=document.createElement('li');var a=document.createElement('a');a.href='/';a.textContent=t;li.appendChild(a);ul.appendChild(li);});nav.replaceChildren(ul);})();".as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/js/auth.js") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                load_fixture(&fix_c, "js__auth.js").unwrap_or_else(|| {
                                    "(function(){var a=document.getElementById('auth-link');if(!a)return;fetch('/api/me',{credentials:'same-origin'}).then(function(r){return r.json();}).then(function(d){if(!d.user)return;var u=d.user,name=u.displayName||u.username;var av=document.createElement('span');av.className='avatar';av.textContent=u.username.slice(0,1).toUpperCase();av.style.setProperty('--h',180);var svg=a.querySelector('svg');if(svg)svg.replaceWith(av);a.href='/account';a.querySelector('.auth-name').textContent=name;});})();".as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/js/gs.js") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                load_fixture(&fix_c, "js__gs.js").unwrap_or_else(|| {
                                    "(function(){function el(tag,attrs){var e=document.createElement(tag);if(attrs)Object.keys(attrs).forEach(function(k){var v=attrs[k];if(v==null||v===false)return;if(k==='class')e.className=v;else if(k==='text')e.textContent=v;else e.setAttribute(k,v===true?'':v);});for(var i=2;i<arguments.length;i++){if(arguments[i])e.append(arguments[i]);}return e;}function avatar(n,c){var a=el('span',{class:'avatar'+(c?' '+c:''),text:(n||'?').slice(0,1).toUpperCase()});a.style.setProperty('--h',210);return a;}function flash(box,msg,kind){box.querySelectorAll(':scope > .flash').forEach(function(f){f.remove();});if(!msg)return;box.prepend(el('div',{class:'flash flash-'+(kind||'error')},el('div',{text:msg})));}function busy(btn,t){var old=btn.textContent;btn.disabled=true;if(t)btn.textContent=t;return function(){btn.disabled=false;btn.textContent=old;};}function api(m,u,b){return fetch(u,{method:m,credentials:'same-origin',headers:b?{'Content-Type':'application/json'}:{},body:b?JSON.stringify(b):undefined}).then(function(r){return r.json().catch(function(){return{};}).then(function(d){if(r.ok)return d;var e=new Error(d.error||'err');e.status=r.status;e.data=d;throw e;});});}window.GS={el:el,icon:function(){return document.createElementNS('http://www.w3.org/2000/svg','svg');},avatar:avatar,flash:flash,busy:busy,api:api,toast:function(){},date:function(){return '2026';},ago:function(){return '刚刚';}};})();".as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/js/login.js") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                load_fixture(&fix_c, "js__login.js").unwrap_or_else(|| {
                                    "(function(){var $=function(s){return document.querySelector(s);};var shell=$('.auth-shell'),page=shell.dataset.page,flashBox=$('#flash');var qs=new URLSearchParams(location.search);var next=/^\\/(?!\\/)/.test(qs.get('next')||'')?qs.get('next'):'/account';function fail(m){GS.flash(flashBox,m,'error');}function data(f){var d={};new FormData(f).forEach(function(v,k){d[k]=v;});return d;}function sub(f,fn){f.addEventListener('submit',function(e){e.preventDefault();if(!f.checkValidity()){var bad=f.querySelector(':invalid');if(bad)bad.focus();fail(bad?bad.validationMessage:'请填写');return;}var btn=f.querySelector('[type=submit]'),done=GS.busy(btn,'请稍候…');GS.flash(flashBox,'');Promise.resolve(fn(data(f))).catch(function(err){fail(err.message);}).finally(done);});}if(page==='login'){sub($('#f-login'),function(d){return GS.api('POST','/api/login',d).then(function(r){if(r.mfa){$('#step-password').hidden=true;$('#callout').hidden=true;$('#step-2fa').hidden=false;$('#title').textContent='两步验证';$('#code').focus();return;}location.href=next;});});$('#code').addEventListener('input',function(){if(/^\\d{6}$/.test(this.value))$('#f-2fa').requestSubmit();});sub($('#f-2fa'),function(d){return GS.api('POST','/api/login/2fa',d).then(function(){location.href=next;});});var pk=$('#passkey-login');if(pk)pk.hidden=true;}})();".as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/js/account.js") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                load_fixture(&fix_c, "js__account.js").unwrap_or_else(|| {
                                    "(function(){var $=function(s){return document.querySelector(s);};GS.api('GET','/api/me').then(function(d){if(!d.user){location.href='/login?next=/account';return;}var u=d.user;$('#head-avatar').replaceChildren(GS.avatar(u.username,'avatar-lg'));$('#head-name').textContent=(u.displayName||u.username)+'（'+u.username+'）';$('#displayName').value=u.displayName;$('#bio').value=u.bio;$('#bio-count').textContent=u.bio.length;$('#email-now').textContent=u.email;$('#uname').textContent=u.username;document.querySelectorAll('[data-panel]').forEach(function(p){p.hidden=p.dataset.panel!=='profile';});});})();".as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/js/main.js") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                load_fixture(&fix_c, "js__main.js").unwrap_or_else(|| Vec::new()),
                            ),
                            ("GET", p) if p.starts_with("/js/") || p.starts_with("/vendor/") || p.starts_with("/cdn-cgi/") => (
                                "200 OK",
                                "application/javascript",
                                String::new(),
                                Vec::new(),
                            ),
                            ("GET", "/login") => (
                                "200 OK",
                                "text/html; charset=utf-8",
                                String::new(),
                                load_fixture(&fix_c, "login").unwrap_or_else(|| {
                                    r#"<!DOCTYPE html><html lang="zh-CN"><head><title>登录 · GoutouStdio</title><link rel="stylesheet" href="/css/tokens.css"><link rel="stylesheet" href="/css/style.css"><link rel="stylesheet" href="/css/auth.css"></head><body><header class="site-header"><div class="container header-inner"><a class="brand" href="/">GoutouStdio</a><nav class="site-nav" id="site-nav"></nav><a id="auth-link" href="/login"><svg class="icon" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/></svg><span class="auth-name">登录</span></a></div></header><script src="/js/nav-config.js"></script><main id="main"><section class="auth-wrap"><div class="auth-shell" data-page="login"><h1 id="title">登录到 GoutouStdio</h1><div id="flash"></div><div class="box auth-box" id="step-password"><form id="f-login" novalidate><div class="field"><label for="identifier">用户名 / 邮箱</label><input id="identifier" name="identifier" required autofocus></div><div class="field"><label for="password">密码</label><input id="password" name="password" type="password" required></div><button class="btn btn-primary btn-block" type="submit">登录</button></form><div class="auth-divider">或</div><button id="passkey-login" type="button">通行密钥</button></div><div class="box auth-box" id="step-2fa" hidden><form id="f-2fa" novalidate><div class="field"><label for="code" id="code-label">验证码</label><input id="code" name="code" maxlength="6" required><p id="code-note"></p></div><button class="btn btn-primary btn-block" type="submit">验证</button></form><button id="use-recovery" type="button">恢复码</button></div><div class="box auth-callout" id="callout">还没有账号？</div></div></section></main><script src="/js/auth.js"></script><script src="/js/gs.js"></script><script src="/js/login.js"></script></body></html>"#.as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/account") => (
                                "200 OK",
                                "text/html; charset=utf-8",
                                String::new(),
                                load_fixture(&fix_c, "probe_account.html").unwrap_or_else(|| {
                                    r##"<!DOCTYPE html><html lang="zh-CN"><head><title>设置 · GoutouStdio</title><link rel="stylesheet" href="/css/tokens.css"><link rel="stylesheet" href="/css/style.css"><link rel="stylesheet" href="/css/auth.css"></head><body><header class="site-header"><div class="container header-inner"><a class="brand" href="/">GoutouStdio</a><nav class="site-nav" id="site-nav"></nav><a id="auth-link" href="/login"><svg class="icon" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/></svg><span class="auth-name">登录</span></a></div></header><script src="/js/nav-config.js"></script><main id="main"><header class="page-head"><span id="head-avatar"></span><h1 id="head-name">设置</h1><p id="head-sub"></p><a id="exam-entry" hidden></a><a id="view-profile" href="/"></a></header><div class="settings-layout"><nav class="navlist"><a href="#profile" data-sec="profile">公开资料</a><a href="#account" data-sec="account">账号</a><a id="nav-admin" hidden></a></nav><div class="settings-main"><div id="flash-top"></div><section data-panel="profile" hidden><form id="f-profile"><input id="displayName" name="displayName"><textarea id="bio" name="bio"></textarea><span id="bio-count">0</span><button type="submit">更新资料</button></form></section><section data-panel="account" hidden><div id="email-now"></div><span id="email-label"></span><div id="email-unverified" hidden></div><button id="resend" type="button"></button><form id="f-email"><input id="newEmail" name="email"><button type="submit"></button></form><b id="uname"></b><a id="profile-url"></a><button id="delete-account" type="button"></button></section><section data-panel="security" hidden><form id="f-password"><button type="submit"></button></form><div id="passkeys"></div><div id="totp-box"></div></section><section data-panel="sessions" hidden><div id="sessions"></div></section><section data-panel="apps" hidden><div id="apps"></div></section><section data-panel="notifications" hidden><div id="subs"></div></section></div></div></main><script src="/js/auth.js"></script><script src="/js/gs.js"></script><script src="/js/account.js"></script></body></html>"##.as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/") => (
                                "200 OK",
                                "text/html; charset=utf-8",
                                String::new(),
                                load_fixture(&fix_c, "index.html").unwrap_or_else(|| {
                                    r#"<!DOCTYPE html><html lang="zh-CN"><head><title>GoutouStdio</title><link rel="stylesheet" href="/css/tokens.css"><link rel="stylesheet" href="/css/style.css"></head><body><header class="site-header"><div class="container header-inner"><a class="brand" href="/">GoutouStdio</a><nav class="site-nav" id="site-nav"></nav><a id="auth-link" href="/login"><svg class="icon" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/></svg><span class="auth-name">登录</span></a></div></header><script src="/js/nav-config.js"></script><main><h1>GoutouStdio Home</h1></main><script src="/js/auth.js"></script></body></html>"#.as_bytes().to_vec()
                                }),
                            ),
                            ("GET", "/api/me") => {
                                if has_valid_cookie {
                                    (
                                        "200 OK",
                                        "application/json",
                                        "Cache-Control: no-store\r\n".to_string(),
                                        r#"{"user":{"username":"spaceuser","displayName":"Space 开发者","email":"dev@goutoustdio.top","emailVerified":true,"bio":"SpaceOS 内核与浏览器开发者","role":"member","department":"核心系统组","examNo":"0413"}}"#.as_bytes().to_vec(),
                                    )
                                } else {
                                    (
                                        "200 OK",
                                        "application/json",
                                        "Cache-Control: no-store\r\n".to_string(),
                                        b"{\"user\":null}".to_vec(),
                                    )
                                }
                            }
                            ("POST", "/api/login") => {
                                *login_c.lock().unwrap() = req_body.clone();
                                if req_body.contains("\"space2fa\"") && req_body.contains("\"SpacePass123!\"") {
                                    (
                                        "200 OK",
                                        "application/json",
                                        "Cache-Control: no-store\r\n".to_string(),
                                        b"{\"mfa\":true}".to_vec(),
                                    )
                                } else if req_body.contains("\"spaceuser\"") && req_body.contains("\"SpacePass123!\"") {
                                    *sid_c.lock().unwrap() = Some("sess_ok_99".to_string());
                                    (
                                        "200 OK",
                                        "application/json",
                                        "Set-Cookie: sid=sess_ok_99; Path=/; HttpOnly; SameSite=Lax\r\nCache-Control: no-store\r\n".to_string(),
                                        b"{\"ok\":true}".to_vec(),
                                    )
                                } else {
                                    (
                                        "401 Unauthorized",
                                        "application/json",
                                        "Cache-Control: no-store\r\n".to_string(),
                                        r#"{"error":"用户名或密码错误"}"#.as_bytes().to_vec(),
                                    )
                                }
                            }
                            ("POST", "/api/login/2fa") => {
                                if req_body.contains("\"123456\"") {
                                    *sid_c.lock().unwrap() = Some("sess_2fa_88".to_string());
                                    (
                                        "200 OK",
                                        "application/json",
                                        "Set-Cookie: sid=sess_2fa_88; Path=/; HttpOnly; SameSite=Lax\r\nCache-Control: no-store\r\n".to_string(),
                                        b"{\"ok\":true}".to_vec(),
                                    )
                                } else {
                                    (
                                        "401 Unauthorized",
                                        "application/json",
                                        "Cache-Control: no-store\r\n".to_string(),
                                        r#"{"error":"验证码错误"}"#.as_bytes().to_vec(),
                                    )
                                }
                            }
                            ("POST", "/api/logout") => {
                                *sid_c.lock().unwrap() = None;
                                (
                                    "200 OK",
                                    "application/json",
                                    "Set-Cookie: sid=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly\r\n".to_string(),
                                    br#"{"ok":true}"#.to_vec(),
                                )
                            }
                            _ => ("404 Not Found", "text/plain", String::new(), b"not found".to_vec()),
                        };

                        let conn_hdr = if close_req { "close" } else { "keep-alive" };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n{extra_hdrs}\r\n",
                            body.len()
                        );
                        if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&body).is_err() {
                            break;
                        }
                        if close_req {
                            break;
                        }
                    }
                });
            }
        });

        let base = format!("http://127.0.0.1:{}", addr.port());
        let mut page = SpacePageHandle::new(20, Arc::clone(&storage), Some(Arc::clone(&pool)), 1280, 800, false, false);

        // Step 1: Load /login
        let login_url = format!("{base}/login");
        let login_resp = sync_fetch("GET", &login_url, &BTreeMap::new(), &[], Some(&storage), false, false);
        assert_eq!(login_resp.status, 200);
        page.load_html(&String::from_utf8_lossy(&login_resp.body), &login_url, text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(2));

        let err_logs: Vec<String> = page
            .host()
            .console_logs
            .iter()
            .filter(|e| e.level >= 2)
            .map(|e| e.message.clone())
            .collect();
        assert!(err_logs.is_empty(), "login page JS errors: {err_logs:?}");
        assert_eq!(page.eval("document.querySelectorAll('#site-nav a').length > 0", text.as_mut()), "true");
        assert_eq!(page.eval("document.getElementById('passkey-login').hidden", text.as_mut()), "true");
        assert_eq!(page.eval("document.getElementById('step-2fa').hidden", text.as_mut()), "true");

        if let Some(path) = screenshot_path("e2e_login_initial.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }

        // Step 2: Submit empty form -> HTML5 validation flash
        let btn_rect = page.eval("JSON.stringify(document.querySelector('#f-login button[type=submit]').getBoundingClientRect())", text.as_mut());
        click_selector(&mut page, "#f-login button[type=submit]", text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_millis(400));
        let step2_flash = page.eval("document.getElementById('flash').textContent", text.as_mut());
        let step2_html = page.eval("document.getElementById('flash').innerHTML", text.as_mut());
        let step2_logs: Vec<String> = page.host().console_logs.iter().map(|c| format!("[{}] {}", c.level, c.message)).collect();
        let step2_valid = page.eval("document.getElementById('f-login').checkValidity() + '|' + (document.getElementById('f-login').querySelector(':invalid') ? document.getElementById('f-login').querySelector(':invalid').id : 'NONE')", text.as_mut());
        assert!(
            !step2_flash.is_empty(),
            "empty submit must display validation flash message (btn_rect={btn_rect}, flash_html={step2_html}, valid={step2_valid}, logs={step2_logs:?})"
        );

        // Step 3: Fill wrong password via real clicks & keystrokes -> live 401 flash error
        click_selector(&mut page, "#identifier", text.as_mut());
        type_text(&mut page, "space2fa", text.as_mut());
        click_selector(&mut page, "#password", text.as_mut());
        type_text(&mut page, "wrongpass", text.as_mut());
        click_selector(&mut page, "#f-login button[type=submit]", text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(2));
        let flash_txt = page.eval("document.getElementById('flash').textContent", text.as_mut());
        assert!(flash_txt.contains("用户名或密码错误"), "expected 401 flash, got '{flash_txt}'");
        assert!(last_login_body.lock().unwrap().contains("\"space2fa\""));

        if let Some(path) = screenshot_path("e2e_login_error.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }

        // Step 4: Enter valid 2FA credentials -> reveal #step-2fa -> type 6 digits -> auto requestSubmit -> HttpOnly cookie -> navigate to /account
        click_selector(&mut page, "#password", text.as_mut());
        page.key_down('a' as i32, "a", 4, text.as_mut()); // Ctrl+A
        page.key_down(0xff08, "", 0, text.as_mut()); // Backspace
        type_text(&mut page, "SpacePass123!", text.as_mut());
        click_selector(&mut page, "#f-login button[type=submit]", text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(2));

        assert_eq!(page.eval("document.getElementById('step-password').hidden", text.as_mut()), "true");
        assert_eq!(page.eval("document.getElementById('step-2fa').hidden", text.as_mut()), "false");

        if let Some(path) = screenshot_path("e2e_login_2fa.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }

        // Type 6-digit TOTP code -> login.js auto-calls #f-2fa.requestSubmit()!
        click_selector(&mut page, "#code", text.as_mut());
        type_text(&mut page, "123456", text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(2));

        // HttpOnly cookie MUST NOT be readable via document.cookie, yet MUST exist in storage for HTTP
        assert!(
            !page.eval("document.cookie", text.as_mut()).contains("sess_2fa_88"),
            "HttpOnly session cookie must be hidden from JS document.cookie"
        );
        assert!(
            storage.lock().unwrap().cookies_for_url(&format!("{base}/api/me")).contains("sid=sess_2fa_88"),
            "HttpOnly session cookie must be attached to HTTP requests"
        );
        let nav_target = page
            .host()
            .pending_navigations
            .last()
            .map(|(u, _)| u.clone())
            .expect("2FA login must navigate to /account");
        assert!(nav_target.ends_with("/account"), "expected /account navigation, got {nav_target}");

        // Step 5: Navigate to /account -> fresh /api/me -> authenticated UI rendered!
        let acc_url = format!("{base}/account");
        let acc_resp = sync_fetch("GET", &acc_url, &BTreeMap::new(), &[], Some(&storage), false, false);
        assert_eq!(acc_resp.status, 200);
        page.load_html(&String::from_utf8_lossy(&acc_resp.body), &acc_url, text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(2));

        let acc_errs: Vec<String> = page
            .host()
            .console_logs
            .iter()
            .filter(|e| e.level >= 2)
            .map(|e| e.message.clone())
            .collect();
        assert!(acc_errs.is_empty(), "account page JS errors: {acc_errs:?}");
        assert!(
            page.eval("document.getElementById('head-name').textContent", text.as_mut())
                .contains("Space 开发者"),
            "account page must render logged-in user displayName"
        );
        assert_eq!(
            page.eval("document.querySelector('#auth-link .auth-name').textContent", text.as_mut()),
            "Space 开发者"
        );
        assert_eq!(
            page.eval("document.getElementById('displayName').value", text.as_mut()),
            "Space 开发者"
        );
        assert_eq!(
            page.eval("document.querySelector('[data-panel=\"profile\"]').hidden", text.as_mut()),
            "false"
        );

        if let Some(path) = screenshot_path("e2e_account_logged_in.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }

        // Step 6: Navigate to Home `/` while logged in -> header shows user avatar + name
        let home_url = format!("{base}/");
        let home_resp = sync_fetch("GET", &home_url, &BTreeMap::new(), &[], Some(&storage), false, false);
        page.load_html(&String::from_utf8_lossy(&home_resp.body), &home_url, text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(2));
        assert_eq!(
            page.eval("document.querySelector('#auth-link .auth-name').textContent", text.as_mut()),
            "Space 开发者"
        );
        assert_eq!(
            page.eval("document.querySelector('#auth-link .avatar').textContent", text.as_mut()),
            "S"
        );

        if let Some(path) = screenshot_path("e2e_home_logged_in.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }

        // Step 7: Logout via Expires=1970 deletes cookie
        let lo = sync_fetch_with_kind(
            "POST",
            &format!("{base}/api/logout"),
            &BTreeMap::new(),
            &[],
            Some(&storage),
            false,
            false,
            FetchKind::Api,
        );
        assert_eq!(lo.status, 200);
        assert!(
            !storage.lock().unwrap().cookies_for_url(&format!("{base}/api/me")).contains("sid="),
            "Expires=1970 Set-Cookie must remove sid cookie"
        );

        // Verify HTTP/1.1 Keep-Alive reused TCP connections across sequential fetches
        let total_reqs = http_reqs.load(Ordering::SeqCst);
        let total_conns = tcp_conns.load(Ordering::SeqCst);
        assert!(
            total_reqs > total_conns,
            "HTTP/1.1 Keep-Alive must reuse sockets (reqs={total_reqs}, tcp_conns={total_conns})"
        );

        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn test_live_goutoustdio_render_and_login_probe() {
        let dir = unique_temp_dir("goutou_live");
        let storage = Arc::new(Mutex::new(BrowserStorage::load_from_dir(dir.clone())));
        let pool = Arc::new(FetchPool::new(Arc::clone(&storage)));
        let mut text = load_test_text();
        let mut page = SpacePageHandle::new(30, Arc::clone(&storage), Some(Arc::clone(&pool)), 1280, 800, false, false);

        // 1. Live home page https://goutoustdio.top/
        let home_resp = sync_fetch("GET", "https://goutoustdio.top/", &BTreeMap::new(), &[], Some(&storage), false, false);
        assert_eq!(home_resp.status, 200, "live home fetch failed: {:?}", home_resp.error);
        page.load_html(&String::from_utf8_lossy(&home_resp.body), &home_resp.final_url, text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(6));
        let home_errs: Vec<_> = page.host().console_logs.iter().filter(|e| e.level >= 2).map(|e| e.message.clone()).collect();
        let home_title = page.host().title.clone();
        let nav_cnt = page.eval("document.querySelectorAll('#site-nav a').length", text.as_mut());
        eprintln!(
            "LIVE HOME: doc={}x{}, title='{home_title}', nav_links={nav_cnt}, js_errs={home_errs:?}",
            page.doc_width(),
            page.doc_height(),
        );
        if let Some(path) = screenshot_path("live_home_top.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }
        if let Some(path) = screenshot_path("live_home_mid.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 760);
            save_canvas_png(&canvas, &path);
        }

        // 2. Live login page https://goutoustdio.top/login
        let login_resp = sync_fetch("GET", "https://goutoustdio.top/login", &BTreeMap::new(), &[], Some(&storage), false, false);
        assert_eq!(login_resp.status, 200, "live login fetch failed: {:?}", login_resp.error);
        page.load_html(&String::from_utf8_lossy(&login_resp.body), &login_resp.final_url, text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(6));
        let login_errs: Vec<_> = page.host().console_logs.iter().filter(|e| e.level >= 2).map(|e| e.message.clone()).collect();
        let login_title = page.host().title.clone();
        let pk_hidden = page.eval("document.getElementById('passkey-login').hidden", text.as_mut());
        eprintln!(
            "LIVE LOGIN: doc={}x{}, title='{login_title}', passkey_hidden={pk_hidden}, js_errs={login_errs:?}",
            page.doc_width(),
            page.doc_height(),
        );
        if let Some(path) = screenshot_path("live_login_initial.png") {
            let mut canvas = Canvas::new(1280, 800, 0xfaf9f5);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }

        // Live login submit (pass SPACE_LIVE_LOGIN_USER & SPACE_LIVE_LOGIN_PASS for real login!)
        let has_real_creds = std::env::var("SPACE_LIVE_LOGIN_USER").is_ok()
            && std::env::var("SPACE_LIVE_LOGIN_PASS").is_ok();
        let probe_user = std::env::var("SPACE_LIVE_LOGIN_USER").unwrap_or_else(|_| "spaceos_verify_probe".to_string());
        let probe_pass = std::env::var("SPACE_LIVE_LOGIN_PASS").unwrap_or_else(|_| "invalid_probe_pw_123".to_string());
        click_selector(&mut page, "#identifier", text.as_mut());
        type_text(&mut page, &probe_user, text.as_mut());
        click_selector(&mut page, "#password", text.as_mut());
        type_text(&mut page, &probe_pass, text.as_mut());
        if let Some(path) = screenshot_path("live_login_filled.png") {
            let mut canvas = Canvas::new(1280, 800, 0x05060a);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }
        click_selector(&mut page, "#f-login button[type=submit]", text.as_mut());
        pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(8));
        let flash_after = page.eval("document.getElementById('flash').textContent", text.as_mut());
        let navs_after = page.host().pending_navigations.clone();
        let logs_after: Vec<String> = page
            .host()
            .console_logs
            .iter()
            .filter(|e| e.level >= 2)
            .map(|e| e.message.clone())
            .collect();
        eprintln!(
            "LIVE LOGIN AFTER SUBMIT: flash='{flash_after}', pending_nav={navs_after:?}, js_errs={logs_after:?}"
        );
        if let Some(path) = screenshot_path("live_login_after_submit.png") {
            let mut canvas = Canvas::new(1280, 800, 0x05060a);
            page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
            save_canvas_png(&canvas, &path);
        }

        if has_real_creds {
            let next_url = navs_after
                .last()
                .map(|(u, _)| u.clone())
                .expect("REAL LIVE LOGIN must trigger navigation to /account!");
            eprintln!("LIVE LOGIN SUCCEEDED -> navigating to {next_url}");
            let acc_resp = sync_fetch("GET", &next_url, &BTreeMap::new(), &[], Some(&storage), false, false);
            assert_eq!(acc_resp.status, 200, "live account fetch failed: {:?}", acc_resp.error);
            page.load_html(&String::from_utf8_lossy(&acc_resp.body), &acc_resp.final_url, text.as_mut());
            pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(8));
            let head_name = page.eval("document.getElementById('head-name') ? document.getElementById('head-name').textContent : ''", text.as_mut());
            let header_auth = page.eval("document.querySelector('#auth-link .auth-name') ? document.querySelector('#auth-link .auth-name').textContent : ''", text.as_mut());
            let acc_errs: Vec<String> = page
                .host()
                .console_logs
                .iter()
                .filter(|e| e.level >= 2)
                .map(|e| e.message.clone())
                .collect();
            eprintln!("LIVE ACCOUNT: head_name='{head_name}', header_auth='{header_auth}', js_errs={acc_errs:?}");
            assert!(!header_auth.is_empty() && header_auth != "登录", "must be authenticated on /account, got header_auth='{header_auth}'");
            if let Some(path) = screenshot_path("live_account_logged_in.png") {
                let mut canvas = Canvas::new(1280, 800, 0x05060a);
                page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
                save_canvas_png(&canvas, &path);
            }

            // Re-open live homepage while authenticated to verify header avatar + user name!
            let home2 = sync_fetch("GET", "https://goutoustdio.top/", &BTreeMap::new(), &[], Some(&storage), false, false);
            assert_eq!(home2.status, 200);
            page.load_html(&String::from_utf8_lossy(&home2.body), &home2.final_url, text.as_mut());
            pump_page_async(&mut page, &pool, text.as_mut(), Duration::from_secs(8));
            let home_auth = page.eval("document.querySelector('#auth-link .auth-name') ? document.querySelector('#auth-link .auth-name').textContent : ''", text.as_mut());
            let home_avatar = page.eval("document.querySelector('#auth-link .avatar') ? document.querySelector('#auth-link .avatar').textContent : ''", text.as_mut());
            eprintln!("LIVE HOME LOGGED IN: auth='{home_auth}', avatar='{home_avatar}'");
            assert!(!home_auth.is_empty() && home_auth != "登录", "logged-in homepage header must show user name");
            if let Some(path) = screenshot_path("live_home_logged_in.png") {
                let mut canvas = Canvas::new(1280, 800, 0x05060a);
                page.draw(&mut canvas, text.as_mut(), Rect::new(0, 0, 1280, 800), 0, 0);
                save_canvas_png(&canvas, &path);
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
