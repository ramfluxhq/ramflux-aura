//! Live A/B benchmark comparing `RFA_TV_TRANSPORT=http` (HTTP/SSE) vs `RFA_TV_TRANSPORT=tcp`
//! (`tv-tcp/v1` 24-byte binary TCP) through the real `OpenAiChatMt` and `OpenAiChatDialogue`
//! adapters against a running `tv serve --enable-ws` server.
//!
//! Run with:
//!   TV_AB_URL=http://127.0.0.1:18180 TV_AB_MODEL=local-model \
//!   CARGO_TARGET_DIR=/tmp/rfa-target cargo test --release -p rfa-adapters \
//!     --test live_tv_tcp_ab -- --ignored --nocapture

use std::time::{Duration, Instant};

use rfa_adapters::dialogue::{DialogueConfig, OpenAiChatDialogue};
use rfa_adapters::mt::{OpenAiChatConfig, OpenAiChatMt};
use rfa_media::{ClauseId, Direction, Lang, SegmentId};
use rfa_ports::{
    CancellationToken, ConversationId, DialogueBackend, DialogueDelta, DialogueMessage,
    DialogueRequest, MtDelta, MtRequest, Translator,
};
use serde_json::json;

fn mt_req(idx: u16, source: Lang, target: Lang, text: &str) -> MtRequest {
    MtRequest {
        clause: ClauseId::new(SegmentId::first(Direction::Incoming), idx),
        source,
        target,
        text: text.into(),
        context: Vec::new(),
        glossary: Vec::new(),
        strict_language: false,
    }
}

fn dlg_req(conversation: &ConversationId, text: &str) -> DialogueRequest {
    DialogueRequest {
        conversation: conversation.clone(),
        messages: vec![DialogueMessage::user(text)],
        lang: Lang::En,
    }
}

fn p50(mut xs: Vec<f64>) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

fn run_mt_suite(url: &str, model: &str, disable_thinking: bool) -> (f64, f64, Vec<String>) {
    let mut cfg = OpenAiChatConfig::new(url, model);
    if disable_thinking {
        cfg.params.insert(
            "chat_template_kwargs".into(),
            json!({"enable_thinking": false}),
        );
    }
    let mt = OpenAiChatMt::new(cfg).expect("build OpenAiChatMt");

    let cases: &[(Lang, Lang, &str)] = &[
        (Lang::Zh, Lang::En, "今天下午三点我们开个产品评审会。"),
        (
            Lang::En,
            Lang::Zh,
            "Please double-check the deployment checklist before releasing.",
        ),
        (Lang::Zh, Lang::En, "这个接口的延迟已经压到二十毫秒以内了。"),
        (
            Lang::En,
            Lang::Zh,
            "Can you share the benchmark report with the team?",
        ),
        (Lang::Zh, Lang::Ru, "明天早上九点半在机场集合。"),
        (
            Lang::Ru,
            Lang::Zh,
            "Мы успешно завершили тестирование новой версии.",
        ),
        (Lang::Zh, Lang::En, "如果网络不稳定，客户端会自动切换协议。"),
        (
            Lang::En,
            Lang::Zh,
            "The local model runs directly on Apple Silicon without cloud calls.",
        ),
    ];

    // Warmup both directions once.
    for (idx, (src, tgt, text)) in [
        (Lang::Zh, Lang::En, "你好。"),
        (Lang::En, Lang::Zh, "Hello."),
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = mt
            .translate(mt_req(idx as u16, src, tgt, text))
            .expect("warmup translate");
        let cancel = CancellationToken::new();
        while let Some(Ok(_)) = s.next(&cancel) {}
    }

    let mut ttfts_ms = Vec::new();
    let mut outputs = Vec::new();
    let wall_start = Instant::now();

    for (idx, (src, tgt, text)) in cases.iter().enumerate() {
        let t0 = Instant::now();
        let mut s = mt
            .translate(mt_req((idx + 10) as u16, *src, *tgt, text))
            .expect("translate");
        let cancel = CancellationToken::new();
        let mut ttft: Option<f64> = None;
        let mut out = String::new();
        while let Some(item) = s.next(&cancel) {
            match item.expect("mt delta") {
                MtDelta::Text(t) => {
                    ttft.get_or_insert_with(|| t0.elapsed().as_secs_f64() * 1000.0);
                    out.push_str(&t);
                }
                MtDelta::Done { .. } => break,
            }
        }
        ttfts_ms.push(ttft.unwrap_or(0.0));
        outputs.push(out.trim().to_owned());
    }

    let wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
    (p50(ttfts_ms), wall_ms, outputs)
}

fn run_dialogue_bargein_suite(
    url: &str,
    model: &str,
    disable_thinking: bool,
) -> (f64, f64, f64, Vec<String>) {
    let mut cfg = DialogueConfig::new(url, model);
    cfg.params.insert("max_tokens".into(), json!(64));
    if disable_thinking {
        cfg.params.insert(
            "chat_template_kwargs".into(),
            json!({"enable_thinking": false}),
        );
    }
    let dlg = OpenAiChatDialogue::new(cfg).expect("build OpenAiChatDialogue");
    let conv = ConversationId::new("tv-ab-conv-1");

    let turns = [
        "Hi! Remember my favorite color is emerald green.",
        "What is a good one-sentence tip for debugging latency?",
        "What color did I ask you to remember?",
    ];

    let mut ttfts_ms = Vec::new();
    let mut replies = Vec::new();
    for prompt in turns {
        let t0 = Instant::now();
        let mut s = dlg.respond(dlg_req(&conv, prompt)).expect("respond");
        let cancel = CancellationToken::new();
        let mut ttft: Option<f64> = None;
        let mut reply = String::new();
        while let Some(item) = s.next(&cancel) {
            match item.expect("dialogue delta") {
                DialogueDelta::Text(t) => {
                    ttft.get_or_insert_with(|| t0.elapsed().as_secs_f64() * 1000.0);
                    reply.push_str(&t);
                }
                DialogueDelta::Done { .. } => break,
            }
        }
        ttfts_ms.push(ttft.unwrap_or(0.0));
        replies.push(reply.trim().to_owned());
    }

    // Barge-in cancel mid-generation, then immediate follow-up turn on the SAME conversation.
    let mut s = dlg
        .respond(dlg_req(
            &conv,
            "Count slowly from one to thirty and explain each number.",
        ))
        .expect("barge-in start");
    let cancel = CancellationToken::new();
    let mut seen = 0usize;
    let mut cancel_started = Instant::now();
    while let Some(item) = s.next(&cancel) {
        if let Ok(DialogueDelta::Text(_)) = item {
            seen += 1;
            if seen >= 2 {
                cancel_started = Instant::now();
                cancel.cancel();
            }
        } else {
            break;
        }
    }
    let barge_in_ms = cancel_started.elapsed().as_secs_f64() * 1000.0;
    drop(s);

    // Follow-up turn right after barge-in.
    let t_follow = Instant::now();
    let mut s2 = dlg
        .respond(dlg_req(&conv, "Stop counting and just say OK."))
        .expect("follow-up");
    let cancel2 = CancellationToken::new();
    let mut follow_ttft = 0.0;
    let mut follow_reply = String::new();
    while let Some(item) = s2.next(&cancel2) {
        match item.expect("follow-up delta") {
            DialogueDelta::Text(t) => {
                if follow_ttft == 0.0 {
                    follow_ttft = t_follow.elapsed().as_secs_f64() * 1000.0;
                }
                follow_reply.push_str(&t);
            }
            DialogueDelta::Done { .. } => break,
        }
    }
    replies.push(follow_reply.trim().to_owned());
    dlg.end_conversation(&conv);
    std::thread::sleep(Duration::from_millis(20));

    (p50(ttfts_ms), barge_in_ms, follow_ttft, replies)
}

#[test]
#[ignore = "requires a running `tv serve --enable-ws` instance; set TV_AB_URL and TV_AB_MODEL"]
fn live_ab_http_sse_vs_tv_tcp() {
    let url = std::env::var("TV_AB_URL").unwrap_or_else(|_| "http://127.0.0.1:18180".into());
    let model = std::env::var("TV_AB_MODEL").unwrap_or_else(|_| "local-model".into());
    let disable_thinking = std::env::var("TV_AB_DISABLE_THINKING")
        .map(|v| v != "0" && v != "false")
        .unwrap_or(true);
    let mode = std::env::var("RFA_TV_TRANSPORT").unwrap_or_else(|_| "auto".into());

    let (mt_ttft, mt_wall, mt_outs) = run_mt_suite(&url, &model, disable_thinking);
    let (dlg_ttft, barge_ms, follow_ttft, dlg_replies) =
        run_dialogue_bargein_suite(&url, &model, disable_thinking);

    println!(
        "TV_AB_RESULT mode={mode} model={model} mt_ttft_p50_ms={mt_ttft:.2} mt_8sent_wall_ms={mt_wall:.1} dlg_ttft_p50_ms={dlg_ttft:.2} barge_in_ms={barge_ms:.2} follow_ttft_ms={follow_ttft:.2}"
    );
    for (i, o) in mt_outs.iter().enumerate() {
        println!("  MT[{i}]: {o}");
    }
    for (i, r) in dlg_replies.iter().enumerate() {
        println!("  DLG[{i}]: {r}");
    }
    assert!(mt_outs.iter().all(|o| !o.is_empty()));
    assert!(dlg_replies.iter().all(|r| !r.is_empty()));
}
