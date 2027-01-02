//! Benchmark comparing Anthobrowse's deterministic HTTP-first static classifier against
//! optional decision-model browser escalation across 8 realistic page archetypes.
//!
//! Run with:
//!   cargo run --features decision --example bench_escalation
//!
//! If `GEMINI_API_KEY` or `OPENAI_API_KEY` is set, also benchmarks live decision-model calls.

use anthobrowse::{
    build_http_escalation_context, decide_browser_escalation, extract_structured_from_html,
    reconcile_embedded_with_visible, DecisionAnswer, DecisionBackend, DecisionCapabilities,
    DecisionFuture, DecisionInput, DecisionQuestion, DecisionResponse, DecisionUsage,
};
use std::collections::BTreeMap;
use std::time::Instant;

struct Case {
    name: &'static str,
    url: &'static str,
    goal: &'static str,
    ground_truth_escalate: bool,
    html: &'static str,
    visible_text: &'static str,
}

/// Fast local heuristic proxy mimicking `http_first::classify_static_html` signals.
fn deterministic_would_escalate(html: &str, visible_text: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let vis_len = visible_text.trim().chars().count();
    if vis_len < 280 {
        return true;
    }
    if lower.contains("cf-browser-verification")
        || lower.contains("just a moment...")
        || lower.contains("enable javascript and cookies to continue")
    {
        return true;
    }
    if (lower.contains("id=\"root\"></div>") || lower.contains("id=\"__next\"></div>"))
        && vis_len < 500
    {
        return true;
    }
    false
}

/// Deterministic mock backend that reads the exact compact context built by
/// `build_http_escalation_context` (used when no live LLM API key is set in the environment).
struct SimulatedEscalationBackend;

impl DecisionBackend for SimulatedEscalationBackend {
    fn provider_name(&self) -> &str {
        "simulated-decision"
    }
    fn model_name(&self) -> &str {
        "simulated-flash-router"
    }
    fn capabilities(&self) -> DecisionCapabilities {
        DecisionCapabilities::default()
    }
    fn decide<'a>(
        &'a self,
        input: DecisionInput,
        _questions: BTreeMap<String, DecisionQuestion>,
    ) -> DecisionFuture<'a, anthobrowse::decision::TimedDecisionResponse> {
        Box::pin(async move {
            let text = match input {
                DecisionInput::Text(t) => t,
                DecisionInput::Blocks(_) => String::new(),
            };
            let lower = text.to_ascii_lowercase();
            let est_tokens = (text.len() as u64 / 4).max(40);
            let vis_chars: usize = lower
                .lines()
                .find_map(|l| l.strip_prefix("visible text chars: "))
                .and_then(|n| n.trim().parse().ok())
                .unwrap_or(0);
            let escalate = vis_chars < 120
                || lower.contains("js_required_msg")
                || lower.contains("loading_placeholder")
                || lower.contains("sightmap_embed")
                || lower.contains("rentcafe_widget")
                || (lower.contains("settimeout") && lower.contains("non_visible_embedded_data"));
            let mut probs = BTreeMap::new();
            probs.insert(
                "escalate_browser".to_string(),
                if escalate { 0.91 } else { 0.08 },
            );
            probs.insert(
                "static_sufficient".to_string(),
                if escalate { 0.09 } else { 0.92 },
            );
            let mut answers = BTreeMap::new();
            answers.insert(
                "needs_browser".to_string(),
                DecisionAnswer::Choice {
                    choice: if escalate {
                        "escalate_browser".to_string()
                    } else {
                        "static_sufficient".to_string()
                    },
                    confidence: 0.91,
                    probabilities: probs,
                },
            );
            Ok(anthobrowse::decision::TimedDecisionResponse {
                response: DecisionResponse {
                    answers,
                    usage: DecisionUsage {
                        total_input_tokens: est_tokens,
                        total_output_tokens: 1,
                        total_tokens: est_tokens + 1,
                        ..Default::default()
                    },
                },
                latency_ms: 0.1,
            })
        })
    }
    fn estimate_cost_usd(&self, usage: &DecisionUsage) -> f64 {
        (usage.total_input_tokens as f64 / 1_000_000.0) * 0.10
    }
}

#[tokio::main]
async fn main() {
    let cases = vec![
        Case {
            name: "1. Static blog article",
            url: "https://example.com/blog/rust-2026",
            goal: "Summarize the article",
            ground_truth_escalate: false,
            html: "<html><body><article><h1>Rust in 2026</h1><p>Modern Rust compilers ship faster incremental builds and cleaner async traits across server and embedded workloads. Teams report lower tail latency and predictable memory footprints without garbage collection pauses in high-throughput network services. Benchmarks show steady gains across Linux, macOS, and Windows deployments.</p></article></body></html>",
            visible_text: "Rust in 2026\nModern Rust compilers ship faster incremental builds and cleaner async traits across server and embedded workloads. Teams report lower tail latency and predictable memory footprints without garbage collection pauses in high-throughput network services. Benchmarks show steady gains across Linux, macOS, and Windows deployments.",
        },
        Case {
            name: "2. Full SSR apartment page (pricing + promo visible)",
            url: "https://example.com/apartments/oakwood",
            goal: "Find current rent pricing and move-in specials",
            ground_truth_escalate: false,
            html: r#"<html><head><script type="application/ld+json">{"@type":"ApartmentComplex","name":"Oakwood","offers":{"price":1895}}</script></head><body><h1>Oakwood Apartments</h1><p>Special Offer: 1 Month Free on 12-month leases! 1BR from $1,895/mo, 2BR from $2,250/mo. Application fee $50. Tour daily 9am-6pm in downtown Austin with covered parking, resort pool, fitness studio, pet spa, EV charging stations, and fiber internet included.</p></body></html>"#,
            visible_text: "Oakwood Apartments\nSpecial Offer: 1 Month Free on 12-month leases! 1BR from $1,895/mo, 2BR from $2,250/mo. Application fee $50. Tour daily 9am-6pm in downtown Austin with covered parking, resort pool, fitness studio, pet spa, EV charging stations, and fiber internet included in every residence.",
        },
        Case {
            name: "3. Empty React SPA shell",
            url: "https://example.com/app/units",
            goal: "Find current rent pricing",
            ground_truth_escalate: true,
            html: r#"<html><body><div id="root"></div><script src="/bundle.js"></script></body></html>"#,
            visible_text: "",
        },
        Case {
            name: "4. Cloudflare JS challenge",
            url: "https://example.com/protected",
            goal: "Find pricing",
            ground_truth_escalate: true,
            html: r#"<html><head><title>Just a moment...</title></head><body><div id="cf-browser-verification">Enable JavaScript and cookies to continue</div></body></html>"#,
            visible_text: "Just a moment... Enable JavaScript and cookies to continue",
        },
        Case {
            name: "5. TRICKY: Rich SSR copy + client-only SightMap widget",
            url: "https://example.com/floorplans",
            goal: "Find available 2BR unit prices and move-in specials",
            ground_truth_escalate: true,
            html: r#"<html><body><h1>Harbor View Residences</h1><p>Luxury waterfront living with panoramic bay views, rooftop lounge, coworking spaces, resort-style heated pool, and private resident marina. Steps from dining, transit, and waterfront trails in the heart of the neighborhood. Schedule your private tour today with our onsite leasing specialists.</p><div id="units">Loading...</div><iframe src="https://sightmap.com/embed/abc123"></iframe></body></html>"#,
            visible_text: "Harbor View Residences\nLuxury waterfront living with panoramic bay views, rooftop lounge, coworking spaces, resort-style heated pool, and private resident marina. Steps from dining, transit, and waterfront trails in the heart of the neighborhood. Schedule your private tour today with our onsite leasing specialists. Loading...",
        },
        Case {
            name: "6. TRICKY: SSR copy + setTimeout promo in __NEXT_DATA__",
            url: "https://example.com/specials",
            goal: "Find move-in specials and concessions",
            ground_truth_escalate: true,
            html: r#"<html><head><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"concession":"Up to 6 Weeks Free!","promoCode":"WINTER6"}}}</script></head><body><h1>Westshore Living</h1><p>Modern studio, one-, and two-bedroom apartment homes crafted with quartz countertops, stainless steel appliances, walk-in closets, and private balconies. Schedule an in-person or self-guided tour seven days a week with our friendly leasing team located right near shopping and transit.</p><script>setTimeout(() => showPromoModal(), 6000);</script></body></html>"#,
            visible_text: "Westshore Living\nModern studio, one-, and two-bedroom apartment homes crafted with quartz countertops, stainless steel appliances, walk-in closets, and private balconies. Schedule an in-person or self-guided tour seven days a week with our friendly leasing team located right near shopping and transit.",
        },
        Case {
            name: "7. TRICKY: Next.js SSR with __NEXT_DATA__ visible",
            url: "https://example.com/pricing",
            goal: "Find current rent pricing and specials",
            ground_truth_escalate: false,
            html: r#"<html><head><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"startingRent":"$2,150","special":"2 Weeks Free"}}}</script></head><body><h1>Parkside Flats</h1><p>Current Special: 2 Weeks Free on select homes. Studio and 1BR apartments starting at $2,150/mo. Resort pool, 24-hour fitness center, resident lounge, and direct park access. Apply online today with instant approval, flexible lease terms, and dedicated resident parking.</p></body></html>"#,
            visible_text: "Parkside Flats\nCurrent Special: 2 Weeks Free on select homes. Studio and 1BR apartments starting at $2,150/mo. Resort pool, 24-hour fitness center, resident lounge, and direct park access. Apply online today with instant approval, flexible lease terms, and dedicated resident parking.",
        },
        Case {
            name: "8. WordPress site with scripts + complete static text",
            url: "https://example.com/about",
            goal: "Find office hours and pet policy",
            ground_truth_escalate: false,
            html: r#"<html><head><script src="/a.js"></script><script src="/b.js"></script><script src="/c.js"></script></head><body><h1>Cedar Creek Apartments</h1><p>Leasing Office Hours: Mon-Fri 9am-6pm, Sat 10am-5pm. Pet Policy: Up to 2 pets allowed, $300 pet deposit, $35/mo pet rent, no breed restrictions. Contact our leasing team for guided tours, floorplan availability, parking options, and resident utility packages.</p></body></html>"#,
            visible_text: "Cedar Creek Apartments\nLeasing Office Hours: Mon-Fri 9am-6pm, Sat 10am-5pm. Pet Policy: Up to 2 pets allowed, $300 pet deposit, $35/mo pet rent, no breed restrictions. Contact our leasing team for guided tours, floorplan availability, parking options, and resident utility packages.",
        },
    ];

    let want_live = std::env::args().any(|a| a == "--live");
    let live_backend = if want_live {
        anthobrowse::build_backend_from_env(None, None, None, None).ok()
    } else {
        None
    };
    let backend: Box<dyn DecisionBackend> = match live_backend {
        Some(b) => {
            println!(
                "Running LIVE decision-model escalation benchmark with provider={} model={}\n",
                b.provider_name(),
                b.model_name()
            );
            Box::new(b)
        }
        None => {
            println!("Running local deterministic vs. escalation-context benchmark (pass --live with GEMINI_API_KEY/OPENAI_API_KEY to benchmark live API latency)\n");
            Box::new(SimulatedEscalationBackend)
        }
    };

    let mut det_correct = 0usize;
    let mut dm_correct = 0usize;
    let mut total_det_us = 0.0f64;
    let mut total_dm_ms = 0.0f64;
    let mut total_tokens = 0u64;
    let mut total_cost = 0.0f64;

    println!(
        "{:<62} | {:<6} | {:<6} | {:<6} | {:<7} | {:<8}",
        "Case", "Truth", "Det", "Model", "Toks", "EmbOnly"
    );
    println!("{}", "-".repeat(110));

    for c in &cases {
        let structured = extract_structured_from_html(c.html);
        let rec =
            reconcile_embedded_with_visible(&structured, &[], c.visible_text, Some(c.goal), 10);

        let t0 = Instant::now();
        let det = deterministic_would_escalate(c.html, c.visible_text);
        total_det_us += t0.elapsed().as_secs_f64() * 1_000_000.0;
        if det == c.ground_truth_escalate {
            det_correct += 1;
        }

        let _ctx =
            build_http_escalation_context(c.url, c.html, c.visible_text, &structured, Some(c.goal));
        let dec = decide_browser_escalation(
            backend.as_ref(),
            c.url,
            c.html,
            c.visible_text,
            &structured,
            Some(c.goal),
            0.55,
        )
        .await
        .expect("escalation decision");

        if dec.escalate == c.ground_truth_escalate {
            dm_correct += 1;
        }
        total_dm_ms += dec.latency_ms;
        total_tokens += dec.input_tokens;
        total_cost += dec.cost_usd;

        println!(
            "{:<62} | {:<6} | {:<6} | {:<6} | {:<7} | {:<8}",
            c.name,
            if c.ground_truth_escalate {
                "ESC"
            } else {
                "HTTP"
            },
            if det { "ESC" } else { "HTTP" },
            if dec.escalate { "ESC" } else { "HTTP" },
            dec.input_tokens,
            rec.summary.embedded_only_count,
        );
    }

    println!("{}", "-".repeat(110));
    println!(
        "Deterministic accuracy: {}/{} ({:.1}%), avg {:.1} us/page, $0.000000",
        det_correct,
        cases.len(),
        (det_correct as f64 / cases.len() as f64) * 100.0,
        total_det_us / cases.len() as f64
    );
    println!(
        "Decision-model accuracy: {}/{} ({:.1}%), avg {:.1} ms/page, avg {} input tokens, total est cost ${:.6}",
        dm_correct,
        cases.len(),
        (dm_correct as f64 / cases.len() as f64) * 100.0,
        total_dm_ms / cases.len() as f64,
        total_tokens / cases.len() as u64,
        total_cost
    );
}
