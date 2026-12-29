#![no_main]

//! `render_payment_page` embeds the invoice, the macaroon and the Cashu
//! request into an HTML page with an inline script, so arbitrary strings in
//! those slots must still render a complete page, and no `<` from the
//! macaroon, the Cashu request or the mint may reach it raw. The four strings
//! arrive NUL-separated in one input so libFuzzer mutates them together.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut parts = data.split(|b| *b == 0);
    let mut next = || String::from_utf8_lossy(parts.next().unwrap_or(&[])).into_owned();
    let invoice = next();
    let macaroon_b64 = next();
    let cashu_payment_request = next();
    let mint = next();
    let request = if !data.len().is_multiple_of(2) {
        Some(cashu_payment_request.as_str())
    } else {
        None
    };

    let render = |macaroon_b64: &str, request: Option<&str>, mint: &str| {
        ngx_l402_core::render_payment_page(
            &invoice,
            i64::from(data.first().copied().unwrap_or(0)) * 1000,
            macaroon_b64,
            data.len().is_multiple_of(2),
            data.len().is_multiple_of(3),
            request,
            std::slice::from_ref(&mint.to_string()),
        )
    };
    let page = render(&macaroon_b64, request, &mint);
    assert!(page.contains("</html>"), "the page must render complete");

    // Both escapers turn every `<` away, so with the same invoice the page
    // must hold as many `<` whatever the other three strings are. The QR
    // code is the same in both pages, so it cancels out.
    // shortcut: the invoice's own slots are not compared, since changing it
    // changes the QR code; upgrade when an escaper there regresses.
    let no_markup = |s: &str| s.replace('<', "~");
    let baseline = render(
        &no_markup(&macaroon_b64),
        request.map(no_markup).as_deref(),
        &no_markup(&mint),
    );
    assert_eq!(
        page.matches('<').count(),
        baseline.matches('<').count(),
        "a string reached the page as raw markup"
    );
});
