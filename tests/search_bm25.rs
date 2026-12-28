mod common;

use chat_history::search_index::{Bm25Backend, INDEX_FILENAME, SearchBackend, SearchRequest};
use chat_history::session::Session;
use serde_json::json;
use std::fs;
use tempfile::TempDir;

fn transcript(tmp: &TempDir, id: &str, texts: &[&str]) -> Session {
    let file = tmp.path().join(format!("{id}.jsonl"));
    write_messages(&file, texts);
    Session {
        id: id.into(),
        source: "claude".into(),
        file: file.to_string_lossy().into(),
        project: format!("/work/{id}"),
        created: "2026-01-01T00:00:00Z".into(),
        ..Session::default()
    }
}

fn write_messages(path: &std::path::Path, texts: &[&str]) {
    let data = texts
        .iter()
        .enumerate()
        .map(|(i, text)| {
            json!({
                "type": "user", "uuid": format!("m{i}"),
                "timestamp": "2026-01-01T00:00:00Z",
                "message": {"role": "user", "content": text}
            })
            .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, data).unwrap();
}

fn search(
    index: &mut dyn SearchBackend,
    sessions: &[Session],
    query: &str,
    limit: usize,
) -> Vec<chat_history::search::SearchResult> {
    index
        .search(&SearchRequest {
            sessions,
            query,
            scope: "all",
            limit,
            timeframe: None,
            group_by_session: false,
        })
        .unwrap()
}

#[test]
fn ungrouped_search_returns_other_sessions_beside_a_long_match() {
    let tmp = TempDir::new().unwrap();
    let long = format!("hotterm {}", "hotterm ".repeat(20_000));
    let mut corpus = vec![transcript(&tmp, "long", &[long.as_str()])];
    for i in 0..10 {
        corpus.push(transcript(
            &tmp,
            &format!("other-{i}"),
            &[&format!("hotterm unique{i} short note")],
        ));
    }
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = index
        .search(&SearchRequest {
            sessions: &corpus,
            query: "hotterm",
            scope: "all",
            limit: 5,
            timeframe: None,
            group_by_session: false,
        })
        .unwrap();
    assert_eq!(
        hits.len(),
        5,
        "passage LIMIT must not hide other conversations: {:?}",
        hits.iter()
            .map(|h| h.session.id.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn grouping_fills_distinct_sessions_and_keeps_additional_matches() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![
        transcript(
            &tmp,
            "busy",
            &["groupneedle one", "groupneedle two", "groupneedle three"],
        ),
        transcript(
            &tmp,
            "other",
            &["Another longer groupneedle discussion with additional context"],
        ),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let request = SearchRequest {
        sessions: &corpus,
        query: "groupneedle",
        scope: "all",
        limit: 2,
        timeframe: None,
        group_by_session: true,
    };
    let hits = index.search(&request).unwrap();
    assert_eq!(hits.len(), 2);
    assert_ne!(hits[0].session.id, hits[1].session.id);
    let busy = hits.iter().find(|hit| hit.session.id == "busy").unwrap();
    assert_eq!(busy.additional_matches.len(), 2);
    let hits = index
        .search(&SearchRequest {
            limit: 1,
            ..request
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].additional_matches.len(), 2);
}

#[test]
fn title_and_prompt_rows_do_not_crowd_out_deeper_matches() {
    let tmp = TempDir::new().unwrap();
    let mut session = transcript(
        &tmp,
        "echo",
        &[
            "Don't use zebrahooks here",
            "second zebrahooks detail about retries",
            "third zebrahooks detail about timeouts",
        ],
    );
    session.summary = "Don't use zebrahooks here".into();
    session.first_prompt = "don't use zebrahooks here".into();
    let corpus = vec![session];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    for group_by_session in [true, false] {
        let hits = index
            .search(&SearchRequest {
                sessions: &corpus,
                query: "zebrahooks",
                scope: "all",
                limit: 5,
                timeframe: None,
                group_by_session,
            })
            .unwrap();
        let mut shown: Vec<_> = hits
            .iter()
            .flat_map(|hit| {
                std::iter::once(&hit.message)
                    .chain(hit.additional_matches.iter().map(|m| &m.message))
            })
            .map(|m| (m.uuid.as_str(), m.content.as_str()))
            .collect();
        shown.sort();
        assert_eq!(
            shown,
            [
                ("m0", "Don't use zebrahooks here"),
                ("m1", "second zebrahooks detail about retries"),
                ("m2", "third zebrahooks detail about timeouts"),
            ],
            "grouped={group_by_session}"
        );
    }
}

#[test]
fn a_real_message_replaces_its_own_synthetic_echo_not_the_title() {
    let tmp = TempDir::new().unwrap();
    let mut session = transcript(
        &tmp,
        "titled",
        &[
            "Don't use zebrahooks here",
            "second zebrahooks detail about retries",
            "third zebrahooks detail about timeouts",
        ],
    );
    // An AI-written title that differs from the first prompt.
    session.summary = "Zebrahooks migration plan".into();
    session.first_prompt = "don't use zebrahooks here".into();
    let corpus = vec![session];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    for group_by_session in [true, false] {
        let hits = index
            .search(&SearchRequest {
                sessions: &corpus,
                query: "zebrahooks",
                scope: "all",
                limit: 5,
                timeframe: None,
                group_by_session,
            })
            .unwrap();
        let mut shown: Vec<_> = hits
            .iter()
            .flat_map(|hit| {
                std::iter::once(&hit.message)
                    .chain(hit.additional_matches.iter().map(|m| &m.message))
            })
            .map(|m| m.uuid.as_str())
            .collect();
        shown.sort();
        assert_eq!(
            shown,
            ["index-title", "m0", "m1"],
            "grouped={group_by_session}"
        );
    }
}

#[test]
fn identical_text_in_two_sessions_stays_two_conversations() {
    let tmp = TempDir::new().unwrap();
    let shared = "Service returned error SHAREDCODE during credential validation.";
    let corpus = vec![
        transcript(&tmp, "first-copy", &[shared]),
        transcript(&tmp, "second-copy", &[shared]),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = index
        .search(&SearchRequest {
            sessions: &corpus,
            query: "SHAREDCODE",
            scope: "all",
            limit: 5,
            timeframe: None,
            group_by_session: true,
        })
        .unwrap();
    let ids: std::collections::BTreeSet<_> =
        hits.iter().map(|hit| hit.session.id.as_str()).collect();
    assert_eq!(
        ids,
        ["first-copy", "second-copy"].into_iter().collect(),
        "duplicate error text must not hide the other conversation: {ids:?}"
    );
    let ungrouped = index
        .search(&SearchRequest {
            sessions: &corpus,
            query: "SHAREDCODE",
            scope: "all",
            limit: 5,
            timeframe: None,
            group_by_session: false,
        })
        .unwrap();
    assert_eq!(ungrouped.len(), 2);
}

#[test]
fn grouped_similar_search_returns_the_requested_conversations() {
    let tmp = TempDir::new().unwrap();
    let names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
    ];
    let corpus: Vec<_> = names
        .iter()
        .map(|name| {
            transcript(
                &tmp,
                &format!("similar-{name}"),
                &[&format!(
                    "legacydrain unique {name} discussion about authentication flow"
                )],
            )
        })
        .collect();
    let hits = chat_history::search_index::search_corpus(
        &corpus,
        &SearchRequest {
            sessions: &corpus,
            query: "legacydrain discussion about authentication flow",
            scope: "similar",
            limit: 3,
            timeframe: None,
            group_by_session: true,
        },
        None,
        false,
    )
    .unwrap();
    assert_eq!(hits.len(), 3);
    let ids: std::collections::BTreeSet<_> = hits.iter().map(|h| h.session.id.clone()).collect();
    assert_eq!(ids.len(), 3);
}

#[test]
fn complete_query_coverage_beats_a_short_partial_mention() {
    let tmp = TempDir::new().unwrap();
    let mut corpus = vec![
        transcript(&tmp, "complete", &["quasar auth"]),
        transcript(&tmp, "partial", &["quasar"]),
    ];
    for i in 0..12 {
        corpus.push(transcript(
            &tmp,
            &format!("common-{i}"),
            &["auth client implementation details"],
        ));
    }
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    // Reversed word order deliberately avoids the phrase bonus.
    let hits = search(&mut index, &corpus, "auth quasar", 10);
    assert_eq!(hits[0].session.id, "complete");
    assert!(hits.iter().any(|hit| hit.session.id == "partial"));
}

#[test]
fn ordered_phrases_win_ties_without_removing_partial_matches() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![
        transcript(
            &tmp,
            "a-reversed",
            &["rotation credential implementation details"],
        ),
        transcript(
            &tmp,
            "z-phrase",
            &["credential rotation implementation details"],
        ),
        transcript(
            &tmp,
            "partial",
            &["credential inspection implementation details"],
        ),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = search(&mut index, &corpus, "credential rotation", 10);
    assert_eq!(hits[0].session.id, "z-phrase");
    assert!(hits.iter().any(|hit| hit.session.id == "partial"));
    assert_eq!(
        search(&mut index, &corpus, "rotation credential", 10)[0]
            .session
            .id,
        "a-reversed"
    );
}

#[test]
fn snippets_follow_the_ranked_passage_and_index_analyzer() {
    let tmp = TempDir::new().unwrap();
    let text = format!(
        "cache introduction {} The café decoder fixes needleprotocol failures.",
        "ordinary background words ".repeat(250)
    );
    let corpus = vec![transcript(&tmp, "excerpt", &[&text])];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    for query in ["cache needleprotocol", "cafe"] {
        let hits = search(&mut index, &corpus, query, 1);
        assert_eq!(hits[0].message.content, text);
        let excerpt = hits[0]
            .snippet
            .as_deref()
            .expect("backend must retain a match-aware excerpt");
        assert!(excerpt.contains("café"), "{excerpt}");
        assert!(excerpt.contains("needleprotocol"), "{excerpt}");
        assert!(excerpt.len() < text.len() / 2);
    }
}

#[test]
fn snippets_are_capped_to_400_characters() {
    let tmp = TempDir::new().unwrap();
    let text = format!("needleprotocol {}", "あ".repeat(5_000));
    let corpus = vec![transcript(&tmp, "long-excerpt", &[&text])];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = search(&mut index, &corpus, "needleprotocol", 1);
    let excerpt = hits[0].snippet.as_deref().expect("excerpt");
    assert!(excerpt.contains("needleprotocol"), "{excerpt}");
    assert!(
        excerpt.chars().count() <= 400,
        "{}",
        excerpt.chars().count()
    );
}

#[test]
fn long_analyzer_queries_still_rank_the_source() {
    let tmp = TempDir::new().unwrap();
    let terms: Vec<String> = (0..100).map(|i| format!("rareterm{i}")).collect();
    let corpus = vec![transcript(&tmp, "source", &[&terms.join(" ")])];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = search(&mut index, &corpus, &terms.join(" "), 5);
    assert_eq!(hits[0].session.id, "source");
}

#[test]
fn exact_acronyms_outrank_short_prefix_only_mentions() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![
        transcript(
            &tmp,
            "sqlite",
            &[
                "SQLite WAL checkpoints preserve committed database transactions while readers remain active.",
            ],
        ),
        transcript(&tmp, "city", &["Waltham headquarters"]),
        transcript(&tmp, "barrier", &["A wall"]),
        transcript(&tmp, "walk", &["Walking around"]),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    assert_eq!(
        search(&mut index, &corpus, "WAL", 4)[0].session.id,
        "sqlite"
    );
    assert_eq!(
        search(&mut index, &corpus, "Walth", 4)[0].session.id,
        "city"
    );
}

#[test]
fn source_refresh_with_identical_messages_keeps_existing_postings() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![transcript(
        &tmp,
        "same",
        &["Existing checkpoint discussion"],
    )];
    let cache = tmp.path().join("cache");
    let mut index = Bm25Backend::open(Some(&cache)).unwrap();
    index.sync(&corpus, false).unwrap();
    let conn = rusqlite::Connection::open(cache.join(INDEX_FILENAME)).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_rewrite BEFORE DELETE ON messages
        BEGIN SELECT RAISE(ABORT, 'unchanged messages must retain postings'); END;",
    )
    .unwrap();
    // Source timestamps change, but parsing yields the same messages.
    write_messages(
        std::path::Path::new(&corpus[0].file),
        &["Existing checkpoint discussion"],
    );
    index.sync(&corpus, false).unwrap();
    assert_eq!(search(&mut index, &corpus, "checkpoint", 4).len(), 1);
    assert!(
        index.sync(&corpus, true).is_err(),
        "explicit rebuild must replace postings"
    );
    conn.execute("UPDATE sessions SET fingerprint = '[0,null]'", [])
        .unwrap();
    assert!(
        index.sync(&corpus, false).is_err(),
        "a changed extraction policy must replace postings"
    );
    conn.execute_batch("DROP TRIGGER reject_rewrite").unwrap();
    write_messages(
        std::path::Path::new(&corpus[0].file),
        &["Changed transaction discussion"],
    );
    index.sync(&corpus, false).unwrap();
    assert!(search(&mut index, &corpus, "checkpoint", 4).is_empty());
    assert_eq!(search(&mut index, &corpus, "transaction", 4).len(), 1);
}

#[test]
fn rare_terms_rank_above_generic_technology_mentions() {
    let tmp = TempDir::new().unwrap();
    let mut corpus = vec![transcript(
        &tmp,
        "answer",
        &["Investigate quasarprotocol handshake failures during client negotiation."],
    )];
    for i in 0..12 {
        corpus.push(transcript(
            &tmp,
            &format!("generic-{i}"),
            &[&format!(
                "Rust implementation and Rust compilation details for ordinary module {i}."
            )],
        ));
    }
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = search(&mut index, &corpus, "rust quasarprotocol", 10);
    assert_eq!(hits[0].session.id, "answer");
    assert!(hits[0].message.final_score > 0.0);
    assert!(hits.iter().all(|h| h.message.final_score.is_finite()));
}

#[test]
fn judged_query_fixture_ranks_the_expected_session_first() {
    let tmp = TempDir::new().unwrap();
    let cases = [
        (
            "protocol",
            "rust quasarprotocol",
            "Diagnose the quasarprotocol handshake during client negotiation.",
        ),
        (
            "filename",
            "src/token_cache.rs",
            "Update src/token_cache.rs to expire credentials after rotation.",
        ),
        (
            "errorcode",
            "ECONNRESET",
            "The upstream returned ECONNRESET after closing a keepalive socket.",
        ),
        (
            "acronym",
            "Go",
            "Our Go service limits concurrent workers with a buffered channel.",
        ),
        (
            "unicode",
            "cafe",
            "The café ordering service processes loyalty account updates.",
        ),
        (
            "identifier",
            "connection_pool",
            "The connection_pool blocks requests when all database leases are occupied.",
        ),
        (
            "multiword",
            "payment webhook",
            "Verify the payment webhook signature before acknowledging the event.",
        ),
        (
            "prefix",
            "authent",
            "Authentication checks the bearer token before routing a request.",
        ),
    ];
    let mut corpus: Vec<Session> = cases
        .iter()
        .map(|(id, _, text)| transcript(&tmp, id, &[*text]))
        .collect();
    for i in 0..12 {
        corpus.push(transcript(
            &tmp,
            &format!("generic-{i}"),
            &[&format!(
                "Rust compiler and Rust implementation details for ordinary module {i}."
            )],
        ));
    }
    let mut bm25 = Bm25Backend::open(None).unwrap();
    bm25.sync(&corpus, false).unwrap();
    for (expected, query, _) in cases {
        let hits = search(&mut bm25, &corpus, query, 5);
        assert_eq!(
            hits.first().map(|hit| hit.session.id.as_str()),
            Some(expected),
            "{query}"
        );
    }
}

#[test]
fn metadata_does_not_short_circuit_transcript_recall() {
    let tmp = TempDir::new().unwrap();
    let mut title = transcript(
        &tmp,
        "title",
        &["Discuss the next release checklist and ownership."],
    );
    title.summary = "authentication".into();
    let content = transcript(
        &tmp,
        "body",
        &["Authentication uses an expiring token checked by the gateway."],
    );
    let corpus = vec![title, content];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = search(&mut index, &corpus, "authentication", 10);
    assert!(hits.iter().any(|h| h.session.id == "title"));
    assert!(hits.iter().any(|h| h.session.id == "body"));
}

#[test]
fn unicode_identifiers_prefixes_short_queries_and_literal_syntax() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![transcript(
        &tmp,
        "code",
        &[
            "Implement authentication using src/parser.rs and connection_pool for café clients.",
            "The C and Go implementations both support 日本語 names in requests.",
        ],
    )];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    for query in [
        "auth",
        "src/parser.rs",
        "connection_pool",
        "cafe",
        "日本語",
        "C",
        "Go",
        "\"auth\" OR * :",
    ] {
        assert!(
            !search(&mut index, &corpus, query, 10).is_empty(),
            "{query}"
        );
    }
    for query in ["", "   ", "*** : \"()", "unfindabletoken"] {
        assert!(search(&mut index, &corpus, query, 10).is_empty(), "{query}");
    }
    let excessive = (0..65)
        .map(|i| format!("term{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let hits = index
        .search(&SearchRequest {
            sessions: &corpus,
            query: &excessive,
            scope: "all",
            limit: 10,
            timeframe: None,
            group_by_session: false,
        })
        .expect("long queries are capped rather than rejected");
    assert!(hits.is_empty());
}

#[test]
fn overlapping_passages_collapse_to_original_messages_and_fill_limit() {
    let tmp = TempDir::new().unwrap();
    let long = format!(
        "{} boundaryneedle {}",
        "日".repeat(1590),
        "tail ".repeat(1500)
    );
    let busy: Vec<String> = (0..12)
        .map(|i| {
            format!(
                "boundaryneedle discussion for unique subsection {} with useful details",
                char::from(b'a' + i)
            )
        })
        .collect();
    let mut texts: Vec<&str> = busy.iter().map(String::as_str).collect();
    texts.push(&long);
    let corpus = vec![
        transcript(&tmp, "busy", &texts),
        transcript(
            &tmp,
            "other",
            &["A separate boundaryneedle reference with a distinct explanation."],
        ),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = search(&mut index, &corpus, "boundaryneedle", 4);
    assert_eq!(hits.len(), 4);
    assert_eq!(hits.iter().filter(|h| h.session.id == "busy").count(), 3);
    assert!(hits.iter().any(|h| h.session.id == "other"));
    let hits = search(&mut index, &corpus, "tail", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.content, long);
}

#[test]
fn filtering_happens_before_limit_and_does_not_change_scores() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![
        transcript(
            &tmp,
            "excluded",
            &["Connection pooling connection pooling connection pooling."],
        ),
        transcript(
            &tmp,
            "included",
            &["Configure connection pooling for the payment gateway."],
        ),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let all = search(&mut index, &corpus, "pooling", 10);
    let filtered = search(&mut index, &corpus[1..], "pooling", 1);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].session.id, "included");
    assert_eq!(
        filtered[0].message.final_score,
        all.iter()
            .find(|h| h.session.id == "included")
            .unwrap()
            .message
            .final_score
    );
    assert!(search(&mut index, &corpus, "pooling", 0).is_empty());
}

#[test]
fn unknown_prompt_timestamps_are_not_replaced_by_session_activity() {
    let tmp = TempDir::new().unwrap();
    let mut s = transcript(&tmp, "untimed", &[]);
    s.modified = chrono::Utc::now().to_rfc3339();
    s.summary = "Current titlemarker".into();
    s.first_prompt = "An unknown promptneedle message from a past conversation".into();
    fs::write(
        &s.file,
        json!({"type":"user", "message":{"role":"user", "content":s.first_prompt}}).to_string(),
    )
    .unwrap();
    let corpus = vec![s];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let mut request = SearchRequest {
        sessions: &corpus,
        query: "promptneedle",
        scope: "all",
        limit: 10,
        timeframe: Some("today"),
        group_by_session: false,
    };
    assert!(index.search(&request).unwrap().is_empty());
    request.query = "titlemarker";
    assert_eq!(index.search(&request).unwrap().len(), 1);
}

#[test]
fn scopes_keep_only_matching_message_kinds() {
    let tmp = TempDir::new().unwrap();
    let s = transcript(&tmp, "scopes", &[]);
    fs::write(&s.file, [
        json!({"type":"user","message":{"role":"user","content":"Investigate needlemarker in the regular conversation."}}),
        json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Read","input":{"file_path":"/src/needlemarker.rs"}}]}}),
        json!({"type":"assistant","message":{"role":"assistant","content":"An error in needlemarker requires investigating the exception."}}),
    ].iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")).unwrap();
    let corpus = vec![s];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    for scope in ["errors", "tools", "files"] {
        let hits = index
            .search(&SearchRequest {
                sessions: &corpus,
                query: "needlemarker",
                scope,
                limit: 10,
                timeframe: None,
                group_by_session: false,
            })
            .unwrap();
        assert!(!hits.is_empty(), "{scope}");
        for hit in hits {
            match scope {
                "errors" => assert!(
                    hit.message.content.contains("error") || !hit.message.error_patterns.is_empty()
                ),
                "tools" => assert!(!hit.message.tool_uses.is_empty()),
                "files" => assert!(!hit.message.files_referenced.is_empty()),
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn persistent_index_refreshes_edits_metadata_deletions_and_rebuilds() {
    let tmp = TempDir::new().unwrap();
    let mut corpus = vec![transcript(
        &tmp,
        "source",
        &["Original uniquebefore message for cache verification."],
    )];
    // Match the shared metadata cache's conservative two-second racy window.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().updated, 1);
    drop(index);
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().unchanged, 1);
    let before = search(&mut index, &corpus, "uniquebefore", 10)[0]
        .message
        .final_score;
    let mut ephemeral = Bm25Backend::open(None).unwrap();
    ephemeral.sync(&corpus, false).unwrap();
    assert_eq!(
        before,
        search(&mut ephemeral, &corpus, "uniquebefore", 10)[0]
            .message
            .final_score
    );
    assert_eq!(index.sync(&corpus, true).unwrap().updated, 1);
    write_messages(
        std::path::Path::new(&corpus[0].file),
        &["Updated uniqueafter message for cache verification."],
    );
    corpus[0].summary = "Renamed uniquetitle".into();
    // A transcript written moments ago is left alone until it is quiet.
    assert_eq!(index.sync(&corpus, false).unwrap().unchanged, 1);
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(index.sync(&corpus, false).unwrap().updated, 1);
    assert!(search(&mut index, &corpus, "uniquebefore", 10).is_empty());
    assert!(!search(&mut index, &corpus, "uniqueafter", 10).is_empty());
    assert!(!search(&mut index, &corpus, "uniquetitle", 10).is_empty());
    fs::remove_file(&corpus[0].file).unwrap();
    assert_eq!(index.sync(&[], false).unwrap().removed, 1);
    assert!(search(&mut index, &corpus, "uniqueafter", 10).is_empty());
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    conn.execute(
        "INSERT INTO passages_fts(passages_fts) VALUES ('integrity-check')",
        [],
    )
    .unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir.join(INDEX_FILENAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

fn command(tmp: &TempDir) -> assert_cmd::Command {
    let mut cmd = common::command("chat-history");
    cmd.env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env(
            "CHAT_HISTORY_FALLBACK_ROOT",
            tmp.path().join("fallback-root"),
        )
        .env_remove("CODEX_HOME")
        .env_remove("CHAT_HISTORY_SEARCH_ENGINE")
        .env_remove("CHAT_HISTORY_SEARCH_GROUP_BY")
        .env_remove("CHAT_HISTORY_NO_CACHE")
        .env_remove("CHAT_HISTORY_CACHE_DIR");
    cmd
}

fn cli_fixture(tmp: &TempDir) {
    let dir = tmp.path().join("projects/demo");
    fs::create_dir_all(&dir).unwrap();
    write_messages(
        &dir.join("11111111-2222-3333-4444-555555555555.jsonl"),
        &["Investigate uniquecli authentication failures during login."],
    );
}

fn indexed_sessions(tmp: &TempDir) -> i64 {
    let path = tmp.path().join(".chat-history/cache").join(INDEX_FILENAME);
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let sessions = count(&db, "SELECT count(*) FROM sessions");
    if sessions == 0 {
        assert_eq!(count(&db, "SELECT count(*) FROM messages"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM passages"), 0);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM passages_fts WHERE passages_fts MATCH 'uniquecli'"
            ),
            0
        );
    }
    sessions
}

#[test]
fn empty_selection_prunes_only_deleted_sessions_in_an_existing_profile() {
    let tmp = TempDir::new().unwrap();
    let search = |extra: &[&str]| {
        command(&tmp)
            .args(["search", "uniquecli", "--json"])
            .args(extra)
            .assert()
            .success();
    };
    search(&[]);
    let cache = tmp.path().join(".chat-history/cache");
    assert!(!cache.join(INDEX_FILENAME).exists());
    cli_fixture(&tmp);
    let other = tmp
        .path()
        .join("projects/demo/aaaaaaaa-2222-4333-8444-555555555555.jsonl");
    write_messages(&other, &["another chat"]);
    search(&[]);
    assert_eq!(indexed_sessions(&tmp), 2);
    fs::remove_file(other).unwrap();
    search(&["--source", "codex"]);
    assert_eq!(indexed_sessions(&tmp), 1);
    fs::remove_dir_all(tmp.path().join("projects")).unwrap();
    // A different profile sharing this directory cannot prune or create an index.
    command(&tmp)
        .env("CLAUDE_CONFIG_DIR", tmp.path().join("other"))
        .args(["search", "uniquecli", "--rebuild-index"])
        .assert()
        .success();
    assert!(
        !fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("profile-"))
    );
    for args in [
        &["--no-cache"][..],
        &["--scope", "similar"],
        &["--limit", "0"],
    ] {
        search(args);
    }
    search(&["--no-cache", "--rebuild-index"]);
    command(&tmp)
        .args(["search", "11111111-2222-3333-4444-555555555555"])
        .assert()
        .success();
    assert_eq!(indexed_sessions(&tmp), 1);
    search(&[]);
    assert_eq!(indexed_sessions(&tmp), 0);
}

#[test]
fn empty_search_leaves_unbound_index_alone_and_warns_on_cleanup_failure() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".chat-history/cache");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(INDEX_FILENAME);
    // Simulate a process stopping between creating the file and binding a profile.
    fs::write(&path, "").unwrap();
    let search = || {
        command(&tmp)
            .args(["search", "uniquecli", "--json"])
            .assert()
            .success()
    };
    search().stderr("");
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    cli_fixture(&tmp);
    search();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER block_cleanup BEFORE DELETE ON sessions BEGIN
         SELECT RAISE(ABORT, 'fixture failure'); END;",
    )
    .unwrap();
    fs::remove_dir_all(tmp.path().join("projects")).unwrap();
    let out = search().stderr(predicates::str::contains("could not refresh search cache"));
    let json: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(json["count"], 0);
    assert_eq!(indexed_sessions(&tmp), 1);
    db.execute_batch("DROP TRIGGER block_cleanup").unwrap();
    search().stderr("");
    assert_eq!(indexed_sessions(&tmp), 0);
}

#[test]
fn empty_search_prunes_the_secondary_profile_without_touching_the_primary() {
    let tmp = TempDir::new().unwrap();
    let second = tmp.path().join("alternate");
    let run = |root: &std::path::Path| {
        command(&tmp)
            .env("CLAUDE_CONFIG_DIR", root)
            .args(["search", "uniquecli"])
            .assert()
            .success();
    };
    cli_fixture(&tmp);
    run(tmp.path());
    fs::remove_dir_all(tmp.path().join("projects")).unwrap();
    run(&second);
    assert_eq!(indexed_sessions(&tmp), 1);

    let other = second.join("projects/demo");
    fs::create_dir_all(&other).unwrap();
    write_messages(
        &other.join("aaaaaaaa-2222-4333-8444-555555555555.jsonl"),
        &["uniquecli"],
    );
    run(&second);
    let cache = tmp.path().join(".chat-history/cache");
    let path = fs::read_dir(cache)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("profile-"))
        .unwrap()
        .path()
        .join(INDEX_FILENAME);
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM sessions"), 1);
    fs::remove_dir_all(other).unwrap();
    run(&second);
    assert_eq!(count(&db, "SELECT count(*) FROM sessions"), 0);
    assert_eq!(indexed_sessions(&tmp), 1);
}

#[test]
fn a_secondary_profile_that_upgrades_first_still_empties_its_old_index() {
    let tmp = TempDir::new().unwrap();
    let second = tmp.path().join("alternate");
    let run = |root: &std::path::Path| {
        command(&tmp)
            .env("CLAUDE_CONFIG_DIR", root)
            .args(["search", "uniquecli"])
            .assert()
            .success();
    };
    cli_fixture(&tmp);
    let other = second.join("projects/demo");
    fs::create_dir_all(&other).unwrap();
    write_messages(
        &other.join("aaaaaaaa-2222-4333-8444-555555555555.jsonl"),
        &["uniquecli"],
    );
    run(tmp.path());
    run(&second);
    let cache = tmp.path().join(".chat-history/cache");
    let separate = fs::read_dir(&cache)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("profile-"))
        .unwrap()
        .path();

    // As an older release left it: no current index anywhere, so the second
    // profile claims the shared directory and never opens its own again.
    fs::remove_dir_all(&cache).unwrap();
    fs::create_dir_all(&separate).unwrap();
    let old = previous_generation_named(&separate, "search-v4.db");
    let size = fs::metadata(&old).unwrap().len();
    age(&old, 2);
    run(&second);
    assert!(cache.join(INDEX_FILENAME).exists());
    assert!(!separate.join(INDEX_FILENAME).exists());
    assert_eq!(fs::metadata(&old).unwrap().len(), size, "still in its week");

    age(&old, 8);
    run(&second);
    assert!(fs::metadata(&old).unwrap().len() < 64 * 1024);
}

#[test]
fn explicit_rebuild_prunes_mass_deletions_even_with_no_matches() {
    for keep in [false, true] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("projects/old");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..101 {
            write_messages(
                &dir.join(format!("{i:08x}-2222-4333-8444-555555555555.jsonl")),
                &["uniquecli"],
            );
        }
        if keep {
            cli_fixture(&tmp);
        }
        let search = |extra: &[&str]| {
            command(&tmp)
                .args(["search", "uniquecli"])
                .args(extra)
                .assert()
                .success();
        };
        search(&[]);
        let left = i64::from(keep);
        assert_eq!(indexed_sessions(&tmp), 101 + left);
        fs::remove_dir_all(&dir).unwrap();
        search(&[]);
        assert_eq!(indexed_sessions(&tmp), 101 + left);
        search(&["--rebuild-index"]);
        assert_eq!(indexed_sessions(&tmp), left);
    }
}

#[test]
fn cli_grouping_preserves_json_contract_and_message_opt_out() {
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    write_messages(
        &tmp.path()
            .join("projects/demo/11111111-2222-3333-4444-555555555555.jsonl"),
        &[
            "uniquecli authentication details",
            "uniquecli transaction details",
            "uniquecli recovery details",
        ],
    );
    for args in [vec![], vec!["--group-by", "session"]] {
        let out = command(&tmp)
            .args(["search", "uniquecli", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(data["count"], 1);
        assert_eq!(
            data["results"][0]["additional_matches"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            data["results"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains("uniquecli")
        );
    }
    let out = command(&tmp)
        .env("CHAT_HISTORY_SEARCH_GROUP_BY", "session")
        .args(["search", "uniquecli", "--json", "--group-by", "message"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["count"], 3);
    assert!(
        data["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hit| hit["additional_matches"].as_array().unwrap().is_empty())
    );
    command(&tmp)
        .args(["search", "uniquecli"])
        .assert()
        .success()
        .stdout(predicates::str::contains("also You:"));
}

#[test]
fn human_search_keeps_tools_and_files_beside_additional_matches() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("projects/demo");
    fs::create_dir_all(&dir).unwrap();
    let lines = [
        json!({"type":"user","uuid":"m0","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"toolbeside uniquecli uniquecli uniquecli uniquecli uniquecli"}}),
        json!({"type":"assistant","uuid":"m1","timestamp":"2026-01-01T00:01:00Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/tmp/toolbeside.rs"}},{"type":"text","text":"toolbeside uniquecli via Read"}]}}),
        json!({"type":"user","uuid":"m2","timestamp":"2026-01-01T00:02:00Z","message":{"role":"user","content":"toolbeside uniquecli wrapup"}}),
    ];
    fs::write(
        dir.join("11111111-2222-3333-4444-555555555555.jsonl"),
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let stdout = String::from_utf8(
        command(&tmp)
            .env("NO_COLOR", "1")
            .args(["search", "toolbeside"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let also = stdout
        .find("also Assistant:")
        .unwrap_or_else(|| panic!("assistant should be an extra match, got:\n{stdout}"));
    let extra = &stdout[also..];
    assert!(
        extra.contains("tools: Read"),
        "additional match must show its tools beside that hit, got:\n{stdout}"
    );
    assert!(
        extra.contains("toolbeside.rs"),
        "additional match must show its files beside that hit, got:\n{stdout}"
    );
    let json: serde_json::Value = serde_json::from_slice(
        &command(&tmp)
            .args(["search", "toolbeside", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let extra_json = &json["results"][0]["additional_matches"];
    assert!(
        extra_json.as_array().unwrap().iter().any(|hit| hit["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "Read")),
        "{extra_json}"
    );
}

#[test]
fn cli_defaults_to_bm25_and_supports_no_cache() {
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    let out = command(&tmp)
        .args(["search", "uniquecli", "--json", "--no-cache"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["count"].as_u64().unwrap() > 0);
    assert!(json["results"][0]["score"].as_f64().unwrap() > 0.0);
    assert!(json["results"][0]["role"].is_string());
    assert!(
        !tmp.path()
            .join(".chat-history/cache")
            .join(INDEX_FILENAME)
            .exists()
    );
    // Flags and settings from older releases are accepted; a legacy engine
    // setting is ignored with a warning.
    command(&tmp)
        .env("CHAT_HISTORY_SEARCH_ENGINE", "legacy")
        .args(["search", "uniquecli", "--deep", "--json"])
        .assert()
        .success()
        .stderr(predicates::str::contains(
            "CHAT_HISTORY_SEARCH_ENGINE is ignored",
        ));
    assert!(
        tmp.path()
            .join(".chat-history/cache")
            .join(INDEX_FILENAME)
            .exists()
    );
    for engine in ["bm25", "BM25"] {
        command(&tmp)
            .args(["search", "uniquecli", "--engine", engine, "--json"])
            .assert()
            .success();
    }
    for value in ["", "BM25"] {
        command(&tmp)
            .env("CHAT_HISTORY_SEARCH_ENGINE", value)
            .args(["search", "uniquecli", "--json"])
            .assert()
            .success()
            .stderr(predicates::prelude::PredicateBooleanExt::not(
                predicates::str::contains("CHAT_HISTORY_SEARCH_ENGINE"),
            ));
    }
    for engine in ["legacy", "unknown"] {
        command(&tmp)
            .args(["search", "uniquecli", "--engine", engine])
            .assert()
            .code(2)
            .stderr(predicates::str::contains(
                "legacy search engine was removed",
            ));
    }
}

#[test]
fn invalid_timeframe_is_a_usage_error() {
    let tmp = TempDir::new().unwrap();
    for tf in ["99999999999999d", "2weeks", "0d", "-5d"] {
        command(&tmp)
            .args(["search", "uniquecli", &format!("--timeframe={tf}")])
            .assert()
            .code(2)
            .stderr(predicates::str::contains("invalid --timeframe"));
    }
}

#[test]
fn corrupt_cache_falls_back_without_changing_search_results() {
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    let dir = tmp.path().join("index");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join(INDEX_FILENAME), "not a database").unwrap();
    let broken = command(&tmp)
        .env("CHAT_HISTORY_CACHE_DIR", &dir)
        .args(["search", "uniquecli", "--json"])
        .output()
        .unwrap();
    let memory = command(&tmp)
        .args(["search", "uniquecli", "--json", "--no-cache"])
        .output()
        .unwrap();
    assert!(
        broken.status.success(),
        "{}",
        String::from_utf8_lossy(&broken.stderr)
    );
    assert_eq!(broken.stdout, memory.stdout);
    assert!(
        String::from_utf8_lossy(&broken.stderr).contains("resetting it in place"),
        "{}",
        String::from_utf8_lossy(&broken.stderr)
    );
}

#[test]
fn corruption_outside_the_sessions_table_is_repaired_once() {
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    let dir = tmp.path().join("index");
    let run = || {
        command(&tmp)
            .env("CHAT_HISTORY_CACHE_DIR", &dir)
            .args(["search", "uniquecli", "--json"])
            .output()
            .unwrap()
    };
    let healthy = run();
    assert!(healthy.status.success());
    // The sessions table stays readable; only the FTS segments are damaged.
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    conn.execute("DELETE FROM passages_fts_data WHERE id > 10", [])
        .unwrap();
    drop(conn);
    let broken = run();
    let stderr = String::from_utf8_lossy(&broken.stderr).to_string();
    assert!(broken.status.success(), "{stderr}");
    assert_eq!(broken.stdout, healthy.stdout);
    assert!(stderr.contains("resetting it in place"), "{stderr}");
    let repaired = run();
    let stderr = String::from_utf8_lossy(&repaired.stderr).to_string();
    assert_eq!(repaired.stdout, healthy.stdout);
    assert!(
        !stderr.contains("Warning"),
        "cache was not repaired: {stderr}"
    );
}

#[test]
fn readable_transcripts_without_messages_are_not_reparsed_every_search() {
    let tmp = TempDir::new().unwrap();
    let session = transcript(&tmp, "empty", &[]);
    fs::write(&session.file, "{\"type\":\"turn_ended\"}\n").unwrap();
    // Match the shared metadata cache's conservative two-second racy window.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let corpus = vec![session];
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    index.sync(&corpus, false).unwrap();
    drop(index);
    // A null signature never matches, so the session is parsed on every sync.
    let stamp: String = rusqlite::Connection::open(dir.join(INDEX_FILENAME))
        .unwrap()
        .query_row("SELECT fingerprint FROM sessions", [], |r| r.get(0))
        .unwrap();
    let stamp: serde_json::Value = serde_json::from_str(&stamp).unwrap();
    assert!(stamp["signature"].is_string(), "{stamp}");
}

#[test]
fn deleted_session_text_is_not_recoverable_from_index_bytes() {
    let tmp = TempDir::new().unwrap();
    let secret = "sk-live-SECRETTOKEN123";
    let corpus = vec![transcript(&tmp, "secret-session", &[secret])];
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    index.sync(&corpus, false).unwrap();
    drop(index);
    fs::remove_file(&corpus[0].file).unwrap();
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    index.sync(&[], false).unwrap();
    drop(index);
    for suffix in ["", "-wal", "-shm"] {
        let path = dir.join(format!("{INDEX_FILENAME}{suffix}"));
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let hay = String::from_utf8_lossy(&bytes);
        assert!(
            !hay.contains(secret),
            "raw secret still in {}",
            path.display()
        );
        assert!(
            !hay.to_lowercase().contains("secrettoken123"),
            "token still in {}",
            path.display()
        );
    }
}

#[test]
#[cfg(unix)]
fn cursor_fingerprints_follow_atomic_database_replacement() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.vscdb");
    let replacement = tmp.path().join("replacement.vscdb");
    for (file, text) in [
        (&path, "old database marker"),
        (&replacement, "new replacement marker"),
    ] {
        let db = rusqlite::Connection::open(file).unwrap();
        db.execute_batch(
            "CREATE TABLE composerHeaders(composerId TEXT PRIMARY KEY, value TEXT);
            CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO composerHeaders VALUES ('replacement', '{}')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO cursorDiskKV VALUES ('bubbleId:replacement:one', ?1)",
            [json!({"type":1,"text":text,"createdAt":"2026-01-01T00:00:00Z"}).to_string()],
        )
        .unwrap();
    }
    let corpus = vec![Session {
        source: "cursor-ide".into(),
        id: "replacement".into(),
        file: path.to_string_lossy().into(),
        ..Session::default()
    }];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    fs::rename(replacement, path).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().updated, 1);
    assert!(search(&mut index, &corpus, "old", 10).is_empty());
    assert_eq!(search(&mut index, &corpus, "new", 10).len(), 1);
}

#[test]
fn cursor_refresh_ignores_unrelated_writes_but_detects_same_size_wal_edits() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.vscdb");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE composerHeaders(composerId TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE unrelated(value TEXT);",
    )
    .unwrap();
    let mut corpus = Vec::new();
    for id in ["first", "second"] {
        db.execute("INSERT INTO composerHeaders VALUES (?1, '{}')", [id])
            .unwrap();
        db.execute("INSERT INTO cursorDiskKV VALUES (?1, ?2)", rusqlite::params![format!("bubbleId:{id}:one"), json!({"type":1,"text":format!("{id} beforemarker"),"createdAt":"2026-01-01T00:00:00Z"}).to_string()]).unwrap();
        corpus.push(Session {
            source: "cursor-ide".into(),
            id: id.into(),
            file: path.to_string_lossy().into(),
            ..Session::default()
        });
    }
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    db.execute("INSERT INTO unrelated VALUES ('settings changed')", [])
        .unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().unchanged, 2);
    db.execute("UPDATE cursorDiskKV SET value=replace(value, 'beforemarker', 'after_marker') WHERE key='bubbleId:first:one'", []).unwrap();
    let stats = index.sync(&corpus, false).unwrap();
    assert_eq!((stats.updated, stats.unchanged), (1, 1));
    assert_eq!(
        search(&mut index, &corpus, "after_marker", 10)[0]
            .session
            .id,
        "first"
    );
    assert_eq!(
        search(&mut index, &corpus, "beforemarker", 10)[0]
            .session
            .id,
        "second"
    );
}

#[test]
fn sqlite_wal_changes_refresh_messages_without_main_database_changes() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.vscdb");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE composerHeaders(composerId TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY, value TEXT);",
    )
    .unwrap();
    let id = "wal-session";
    conn.execute("INSERT INTO composerHeaders VALUES (?1, '{}')", [id])
        .unwrap();
    conn.execute("INSERT INTO cursorDiskKV VALUES (?1, ?2)", rusqlite::params![format!("bubbleId:{id}:one"),
        json!({"type":1,"text":"Original walbefore message about authentication.","createdAt":"2026-01-01T00:00:00Z"}).to_string()]).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let corpus = vec![Session {
        source: "cursor-ide".into(),
        id: id.into(),
        file: path.to_string_lossy().into(),
        ..Session::default()
    }];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().unchanged, 1);
    assert!(!search(&mut index, &corpus, "walbefore", 10).is_empty());
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    conn.execute("UPDATE cursorDiskKV SET value=?1", [json!({"type":1,"text":"Changed walafter message about authentication.","createdAt":"2026-01-01T00:00:00Z"}).to_string()]).unwrap();
    assert_eq!(before, fs::metadata(&path).unwrap().modified().unwrap());
    assert_eq!(index.sync(&corpus, false).unwrap().updated, 1);
    assert!(search(&mut index, &corpus, "walbefore", 10).is_empty());
    assert!(!search(&mut index, &corpus, "walafter", 10).is_empty());
}

#[test]
fn locked_cache_searches_the_index_as_it_stands() {
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    command(&tmp)
        .args(["search", "uniquecli", "--json"])
        .assert()
        .success();
    write_messages(
        &tmp.path()
            .join("projects/demo/11111111-2222-3333-4444-555555555555.jsonl"),
        &["Investigate uniquecli authentication failures during login. extra uniquecli refresh"],
    );
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let conn =
        rusqlite::Connection::open(tmp.path().join(".chat-history/cache").join(INDEX_FILENAME))
            .unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    // The recent source needs a refresh that the held write lock blocks: the
    // index on disk is searched as it stands, not rebuilt in memory.
    let output = command(&tmp)
        .args(["search", "uniquecli", "--json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("could not update search cache"), "{stderr}");
    assert!(!stderr.contains("in-memory BM25"), "{stderr}");
    assert!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["count"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn uuid_lookup_and_quoted_uuid_fallback() {
    let tmp = TempDir::new().unwrap();
    let uuid = "12345678-abcd-4321-8888-123456789abc";
    let corpus = vec![
        transcript(
            &tmp,
            uuid,
            &["A directly addressable session about deployment."],
        ),
        transcript(
            &tmp,
            "mention",
            &[&format!(
                "We discussed session {uuid} in yesterday's retrospective."
            )],
        ),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    assert_eq!(
        search(&mut index, &corpus, &uuid.to_uppercase(), 10)[0]
            .session
            .id,
        uuid
    );
    assert_eq!(
        search(&mut index, &corpus[1..], uuid, 10)[0].session.id,
        "mention"
    );
    assert!(search(&mut index, &corpus, uuid, 0).is_empty());
}

#[test]
fn concurrent_profiles_search_their_own_consistent_snapshot() {
    let tmp = TempDir::new().unwrap();
    let directory = tmp.path().join("index");
    drop(Bm25Backend::open(Some(&directory)).unwrap());
    let a = vec![transcript(
        &tmp,
        "profile-a",
        &["Profilealpha conversation about needleconcurrent behavior."],
    )];
    let b = vec![transcript(
        &tmp,
        "profile-b",
        &["Profilebeta conversation about needleconcurrent behavior."],
    )];
    std::thread::scope(|scope| {
        for corpus in [&a, &b] {
            let directory = &directory;
            scope.spawn(move || {
                for _ in 0..8 {
                    let hits = chat_history::search_index::search_corpus(
                        corpus,
                        &SearchRequest {
                            sessions: corpus,
                            query: "needleconcurrent",
                            scope: "all",
                            limit: 10,
                            timeframe: None,
                            group_by_session: false,
                        },
                        Some(directory),
                        false,
                    )
                    .unwrap();
                    assert_eq!(hits.len(), 1);
                    assert_eq!(hits[0].session.id, corpus[0].id);
                }
            });
        }
    });
}

#[test]
fn numeric_error_codes_are_distinct_search_results() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![transcript(
        &tmp,
        "errors",
        &[
            "Service returned error E100 during credential validation.",
            "Service returned error E200 during credential validation.",
            "Service returned error E100 during credential validation.",
        ],
    )];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = search(&mut index, &corpus, "credential", 10);
    assert_eq!(hits.len(), 2);
}

#[test]
fn per_session_cap_applies_across_transcript_copies() {
    let tmp = TempDir::new().unwrap();
    let mut a = transcript(
        &tmp,
        "copy-a",
        &[
            "copyneedle alpha workstream implements the gateway service.",
            "copyneedle beta workstream checks deployment credentials.",
            "copyneedle gamma workstream reviews the release pipeline.",
        ],
    );
    let mut b = transcript(
        &tmp,
        "copy-b",
        &[
            "copyneedle delta workstream fixes the request validator.",
            "copyneedle epsilon workstream adds new integration checks.",
            "copyneedle zeta workstream rotates the signing certificates.",
        ],
    );
    a.id = "same-session".into();
    b.id = a.id.clone();
    let corpus = vec![a, b];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    assert_eq!(search(&mut index, &corpus, "copyneedle", 10).len(), 3);
}

#[test]
fn prompt_preview_must_match_the_message_whose_timestamp_it_uses() {
    let tmp = TempDir::new().unwrap();
    let mut s = transcript(&tmp, "preview", &[]);
    s.first_prompt = "Original promptneedle discussed during an older conversation.".into();
    fs::write(&s.file, [
        json!({"type":"user", "timestamp":chrono::Utc::now().to_rfc3339(), "message":{"role":"user","content":"An unrelated warmup message before the stored conversation."}}),
        json!({"type":"user", "timestamp":"2020-01-01T00:00:00Z", "message":{"role":"user","content":s.first_prompt}}),
    ].iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")).unwrap();
    let corpus = vec![s];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    let hits = index
        .search(&SearchRequest {
            sessions: &corpus,
            query: "promptneedle",
            scope: "all",
            limit: 10,
            timeframe: Some("today"),
            group_by_session: false,
        })
        .unwrap();
    assert!(hits.is_empty());
}

#[test]
fn passage_boundaries_do_not_create_fake_word_prefixes() {
    let tmp = TempDir::new().unwrap();
    let content = format!(
        "{}headsuffixneedle{}",
        "pad ".repeat(349),
        " extra".repeat(100)
    );
    let corpus = vec![transcript(&tmp, "boundaries", &[&content])];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    assert!(search(&mut index, &corpus, "suffixneedle", 10).is_empty());
    assert_eq!(search(&mut index, &corpus, "headsuffixneedle", 10).len(), 1);
}

#[test]
fn query_analysis_preserves_unicode_and_identifier_structure() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![
        transcript(
            &tmp,
            "unicode-target",
            &["The cafeteria service handles lunch orders and payments."],
        ),
        transcript(
            &tmp,
            "unicode-decoy",
            &["The cafe repairs its espresso machines every morning."],
        ),
        transcript(
            &tmp,
            "path-target",
            &["Inspect src/token_cache.rs to debug credential expiration."],
        ),
        transcript(
            &tmp,
            "path-decoy",
            &["Inspect src/router.rs to debug downstream request dispatch."],
        ),
    ];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    for (query, expected) in [
        ("cafe\u{301}te\u{301}ria", "unicode-target"),
        ("src/token_cache.rs", "path-target"),
    ] {
        let hits = search(&mut index, &corpus, query, 10);
        assert_eq!(hits.len(), 1, "{query}");
        assert_eq!(hits[0].session.id, expected);
    }
}

#[test]
fn cache_commit_failure_does_not_discard_valid_results() {
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    let dir = tmp.path().join("index");
    drop(Bm25Backend::open(Some(&dir)).unwrap());
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    // Deterministically fail COMMIT after synchronization and retrieval succeed.
    conn.execute_batch(
        "CREATE TABLE commit_guard (
        missing_id INTEGER REFERENCES sessions(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER fail_commit AFTER INSERT ON messages BEGIN
          INSERT INTO commit_guard VALUES (-1);
        END;",
    )
    .unwrap();
    let output = command(&tmp)
        .env("CHAT_HISTORY_CACHE_DIR", &dir)
        .args(["search", "uniquecli", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["count"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("could not save search cache"));
    assert_eq!(
        conn.query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn missing_fts_asset_is_rebuilt_from_existing_message_rows() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![transcript(
        &tmp,
        "repair",
        &["Repairneedle verifies the derived full text index."],
    )];
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    index.sync(&corpus, false).unwrap();
    drop(index);
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    conn.execute_batch("DROP TABLE passages_fts").unwrap();
    drop(conn);
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().unchanged, 1);
    assert_eq!(search(&mut index, &corpus, "repairneedle", 10).len(), 1);
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    conn.execute(
        "INSERT INTO passages_fts(passages_fts, rank) VALUES ('integrity-check', 1)",
        [],
    )
    .unwrap();
}

#[test]
#[ignore = "Synthetic release-mode performance comparison; run with --ignored --nocapture"]
fn benchmark_cold_and_warm() {
    use std::time::Instant;
    let tmp = TempDir::new().unwrap();
    let mut corpus = Vec::new();
    for session in 0..250 {
        let messages: Vec<String> = (0..20)
            .map(|message| {
                format!(
                    "Investigate component{session} operation{message}: {} marker{session}.",
                    "The request handler validates credentials and opens a connection. ".repeat(8)
                )
            })
            .collect();
        corpus.push(transcript(
            &tmp,
            &format!("s{session}"),
            &messages.iter().map(String::as_str).collect::<Vec<_>>(),
        ));
    }
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let directory = tmp.path().join("index");
    let start = Instant::now();
    let mut index = Bm25Backend::open(Some(&directory)).unwrap();
    index.sync(&corpus, false).unwrap();
    let cold = start.elapsed();
    drop(index);
    let start = Instant::now();
    let mut index = Bm25Backend::open(Some(&directory)).unwrap();
    let stats = index.sync(&corpus, false).unwrap();
    assert_eq!(stats.unchanged, corpus.len());
    let warm = start.elapsed();
    let start = Instant::now();
    assert!(!search(&mut index, &corpus, "marker137", 15).is_empty());
    let query = start.elapsed();
    eprintln!(
        "250 sessions / 5000 messages: cold={cold:?}; warm open+sync={warm:?}; BM25 query={query:?}"
    );
}

fn count(conn: &rusqlite::Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn age(path: &std::path::Path, days: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

/// A previous-generation database with enough content to be worth reclaiming.
fn previous_generation(dir: &std::path::Path) -> std::path::PathBuf {
    previous_generation_named(dir, "search-v1.db")
}

fn previous_generation_named(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    // The tables every earlier generation created.
    filled_database(
        &dir.join(name),
        "sessions",
        "CREATE TABLE messages (id INTEGER PRIMARY KEY);
         CREATE TABLE passages (id INTEGER PRIMARY KEY, content TEXT);
         CREATE VIRTUAL TABLE passages_fts USING fts5(content, content='passages');",
    )
}

fn filled_database(path: &std::path::Path, table: &str, extra: &str) -> std::path::PathBuf {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE {table} (key TEXT PRIMARY KEY, fingerprint TEXT NOT NULL); {extra}"
    ))
    .unwrap();
    let filler = "x".repeat(1024);
    for i in 0..512 {
        conn.execute(
            &format!("INSERT INTO {table} VALUES (?1, ?2)"),
            rusqlite::params![i.to_string(), filler],
        )
        .unwrap();
    }
    drop(conn);
    assert!(fs::metadata(path).unwrap().len() > 256 * 1024);
    path.to_path_buf()
}

#[test]
fn opening_the_index_empties_a_previous_generation_unused_for_a_week_in_place() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("index");
    fs::create_dir(&dir).unwrap();
    let old: Vec<_> = [
        "search-v1.db",
        "search-v2.db",
        "search-v3.db",
        "search-v4.db",
    ]
    .into_iter()
    .map(|name| previous_generation_named(&dir, name))
    .collect();
    for path in &old {
        age(path, 8);
    }
    assert_eq!(INDEX_FILENAME, "search-v5.db");
    drop(Bm25Backend::open(Some(&dir)).unwrap());
    assert!(dir.join(INDEX_FILENAME).exists());
    for path in &old {
        // Never unlinked: another binary may hold it open. Reset through SQLite instead.
        assert!(path.exists());
        assert!(fs::metadata(path).unwrap().len() < 64 * 1024);
        let conn = rusqlite::Connection::open(path).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM sqlite_schema"), 0);
    }
}

#[test]
fn an_unrelated_database_under_an_old_index_name_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("index");
    fs::create_dir(&dir).unwrap();
    for name in [
        "search-v1.db",
        "search-v2.db",
        "search-v3.db",
        "search-v4.db",
    ] {
        // Sharing one table name with the index is not enough.
        let path = filled_database(&dir.join(name), "sessions", "");
        age(&path, 30);
        let before = fs::read(&path).unwrap();
        drop(Bm25Backend::open(Some(&dir)).unwrap());
        assert!(fs::read(&path).unwrap() == before, "{name} changed");
    }
}

#[cfg(unix)]
#[test]
fn a_previous_generation_behind_a_symlink_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("index");
    fs::create_dir(&dir).unwrap();
    let target = previous_generation_named(tmp.path(), "elsewhere.db");
    age(&target, 30);
    let before = fs::read(&target).unwrap();
    std::os::unix::fs::symlink(&target, dir.join("search-v3.db")).unwrap();
    drop(Bm25Backend::open(Some(&dir)).unwrap());
    assert!(fs::read(&target).unwrap() == before, "the target changed");
}

#[test]
fn a_previous_generation_with_a_writer_in_progress_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("index");
    fs::create_dir(&dir).unwrap();
    let v1 = previous_generation(&dir);
    age(&v1, 30);
    let holder = rusqlite::Connection::open(&v1).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    drop(Bm25Backend::open(Some(&dir)).unwrap());
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    holder.execute_batch("COMMIT").unwrap();
    assert_eq!(count(&holder, "SELECT count(*) FROM sessions"), 512);
}

#[test]
fn a_recently_used_previous_generation_is_kept_for_its_binary() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("index");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("search-v1.db"), "fresh").unwrap();
    age(&dir.join("search-v1.db"), 2);
    drop(Bm25Backend::open(Some(&dir)).unwrap());
    assert!(dir.join("search-v1.db").exists());
}

#[test]
fn a_previous_generation_with_live_sidecars_is_left_for_its_binary() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("index");
    fs::create_dir(&dir).unwrap();
    let live = ["search-v1.db", "search-v1.db-wal", "search-v1.db-shm"];
    for name in live {
        fs::write(dir.join(name), "in use").unwrap();
        age(&dir.join(name), 30);
    }
    drop(Bm25Backend::open(Some(&dir)).unwrap());
    assert!(dir.join(INDEX_FILENAME).exists());
    for name in live {
        assert!(
            dir.join(name).exists(),
            "{name} must not be removed while open"
        );
    }
}

#[test]
fn full_text_rows_are_written_once_without_an_insert_trigger() {
    let tmp = TempDir::new().unwrap();
    let mut corpus = vec![
        transcript(
            &tmp,
            "one",
            &["Directneedle first message", "second message"],
        ),
        transcript(&tmp, "two", &["Directneedle in another session"]),
    ];
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    index.sync(&corpus, false).unwrap();
    assert_eq!(search(&mut index, &corpus, "directneedle", 10).len(), 2);
    drop(index);
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND name = 'passages_insert'"
        ),
        0,
        "inserts must not go through a trigger"
    );
    conn.execute_batch(
        "CREATE VIRTUAL TABLE temp.vocab USING fts5vocab('main', 'passages_fts', 'row')",
    )
    .unwrap();
    let postings = "SELECT doc || '/' || cnt FROM vocab WHERE term = 'directneedle'";
    let posting: String = conn.query_row(postings, [], |r| r.get(0)).unwrap();
    assert_eq!(posting, "2/2", "each passage indexed exactly once");
    conn.execute(
        "INSERT INTO passages_fts(passages_fts, rank) VALUES ('integrity-check', 1)",
        [],
    )
    .unwrap();
    drop(conn);
    let removed = corpus.pop().unwrap();
    fs::remove_file(&removed.file).unwrap();
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().removed, 1);
    assert_eq!(search(&mut index, &corpus, "directneedle", 10).len(), 1);
    drop(index);
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE temp.vocab USING fts5vocab('main', 'passages_fts', 'row')",
    )
    .unwrap();
    let posting: String = conn.query_row(postings, [], |r| r.get(0)).unwrap();
    assert_eq!(posting, "1/1", "deleted passages leave the full-text index");
}

#[test]
#[cfg(unix)]
fn read_only_home_cache_falls_back_to_a_private_temp_copy_without_rebuilding() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    let temp_root = tmp.path().join("tmpdir");
    fs::create_dir(&temp_root).unwrap();
    let fallback = temp_root.join("chat-history-test");
    let run = || {
        let mut cmd = command(&tmp);
        cmd.env("CHAT_HISTORY_FALLBACK_ROOT", &fallback)
            .args(["search", "uniquecli", "--json"]);
        cmd.output().unwrap()
    };
    let warm = run();
    assert!(warm.status.success());
    let home_cache = tmp.path().join(".chat-history/cache");
    assert!(home_cache.join(INDEX_FILENAME).exists());
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let _restore = Restore(home_cache.clone());
    fs::set_permissions(&home_cache, fs::Permissions::from_mode(0o500)).unwrap();

    // A listing needs the metadata catalog only; the search index is not copied.
    let listing = command(&tmp)
        .env("CHAT_HISTORY_FALLBACK_ROOT", &fallback)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&listing.stderr);
    assert!(listing.status.success(), "{stderr}");
    assert!(
        stderr.contains("not writable"),
        "one note when created: {stderr}"
    );
    assert!(fallback.join("cache/catalog-v1.db").exists());
    assert!(!fallback.join("cache").join(INDEX_FILENAME).exists());

    let first = run();
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "{stderr}");
    assert!(!stderr.contains("not writable"), "quiet on reuse: {stderr}");
    assert!(!stderr.contains("in-memory BM25"), "{stderr}");
    assert!(
        !stderr.contains("Updating search index"),
        "seeded copy must not rebuild: {stderr}"
    );
    assert_eq!(first.stdout, warm.stdout);
    assert_eq!(
        fs::metadata(&fallback).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(fallback.join("cache").join(INDEX_FILENAME).exists());

    let second = run();
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "{stderr}");
    assert!(!stderr.contains("not writable"), "quiet on reuse: {stderr}");
    assert_eq!(second.stdout, warm.stdout);
}

#[test]
fn a_transcript_that_cannot_be_read_keeps_its_indexed_messages() {
    let tmp = TempDir::new().unwrap();
    let corpus = vec![transcript(
        &tmp,
        "source",
        &["First keptalpha message.", "Second keptbeta message."],
    )];
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().updated, 1);
    assert!(!search(&mut index, &corpus, "keptbeta", 10).is_empty());

    // A path that opens but fails every read: a read failure, not a
    // transcript that became empty.
    let file = std::path::Path::new(&corpus[0].file);
    fs::remove_file(file).unwrap();
    fs::create_dir(file).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    index.sync(&corpus, false).unwrap();
    assert!(!search(&mut index, &corpus, "keptalpha", 10).is_empty());
    assert!(!search(&mut index, &corpus, "keptbeta", 10).is_empty());

    // Readable again: the next sync parses it, though its size and time say
    // nothing changed since the failed read.
    fs::remove_dir(file).unwrap();
    write_messages(file, &["Rewritten keptgamma message."]);
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(index.sync(&corpus, false).unwrap().updated, 1);
    assert!(!search(&mut index, &corpus, "keptgamma", 10).is_empty());
    assert!(search(&mut index, &corpus, "keptbeta", 10).is_empty());
}

#[test]
fn a_locked_cursor_database_keeps_its_indexed_messages() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.vscdb");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE composerHeaders(composerId TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY, value TEXT);",
    )
    .unwrap();
    let id = "locked-session";
    conn.execute("INSERT INTO composerHeaders VALUES (?1, '{}')", [id])
        .unwrap();
    let bubble =
        |text: &str| json!({"type":1,"text":text,"createdAt":"2026-01-01T00:00:00Z"}).to_string();
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
        rusqlite::params![
            format!("bubbleId:{id}:one"),
            bubble("Original lockedbefore message.")
        ],
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let corpus = vec![Session {
        source: "cursor-ide".into(),
        id: id.into(),
        file: path.to_string_lossy().into(),
        ..Session::default()
    }];
    let mut index = Bm25Backend::open(None).unwrap();
    index.sync(&corpus, false).unwrap();
    assert!(!search(&mut index, &corpus, "lockedbefore", 10).is_empty());

    // The conversation changes, then another process locks the database
    // while the sync reads it: every query fails with SQLITE_BUSY.
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
        rusqlite::params![
            format!("bubbleId:{id}:two"),
            bubble("Later lockedafter message.")
        ],
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
    index.sync(&corpus, false).unwrap();
    assert!(!search(&mut index, &corpus, "lockedbefore", 10).is_empty());

    conn.execute_batch("COMMIT").unwrap();
    index.sync(&corpus, false).unwrap();
    assert!(!search(&mut index, &corpus, "lockedbefore", 10).is_empty());
    assert!(!search(&mut index, &corpus, "lockedafter", 10).is_empty());
}

#[test]
fn a_shared_cache_keeps_provider_profiles_ranked_independently() {
    let tmp = TempDir::new().unwrap();
    for profile in ["a", "b"] {
        let dir = tmp.path().join(profile).join("projects/demo");
        fs::create_dir_all(&dir).unwrap();
        let terms = if profile == "a" {
            vec!["albatross", "kestrel", "kestrel", "other", "other", "other"]
        } else {
            vec!["albatross"; 20]
        };
        for (n, term) in terms.iter().enumerate() {
            write_messages(
                &dir.join(format!("{profile}0000000-2222-4333-8444-{n:012}.jsonl")),
                &[&format!("investigate the {term} today")],
            );
        }
    }
    let run = |profile: &str, extra: &[&str]| {
        let result = command(&tmp)
            .env("CLAUDE_CONFIG_DIR", tmp.path().join(profile))
            .args(["search", "albatross kestrel", "--json", "--limit", "2"])
            .args(extra)
            .output()
            .unwrap();
        assert!(result.status.success(), "{:?}", result.stderr);
        let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(json["count"], 2);
        json["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["session_id"].clone())
            .collect::<Vec<_>>()
    };
    let baseline = run("a", &["--no-cache"]);
    assert_eq!(run("a", &[]), baseline);
    assert_ne!(run("b", &[]), baseline);
    assert_eq!(run("a", &[]), baseline);
    assert_eq!(run("a", &["--rebuild-index"]), baseline);
}

#[test]
fn legacy_writers_cannot_change_rankings_or_share_the_current_index() {
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    let dir = tmp.path().join("cache");
    fs::create_dir(&dir).unwrap();
    let old = dir.join("search-v3.db");
    let run = |root: &str, trace: &str| {
        let out = command(&tmp)
            .env("CHAT_HISTORY_CACHE_DIR", &dir)
            .env("CODEX_HOME", tmp.path().join(root))
            .env("CHAT_HISTORY_TRACE", trace)
            .args(["search", "uniquecli", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("chat-history plan"), "{stderr}");
        assert!(!stderr.contains("chat-history cache"), "{stderr}");
        assert!(!stderr.contains("corrupt"), "{stderr}");
        out.stdout
    };
    for data in ["previous client", "later write by previous client"] {
        fs::write(&old, data).unwrap();
        assert_eq!(run("codex", "0"), run("codex/", ""));
        assert_eq!(fs::read_to_string(&old).unwrap(), data);
    }
    assert!(dir.join(INDEX_FILENAME).is_file());
    assert!(
        !fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("profile-"))
    );
}

#[cfg(unix)]
#[test]
fn fallback_seeds_the_secondary_profile_without_copying_the_primary() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    cli_fixture(&tmp);
    let home = tmp.path().join(".chat-history/cache");
    let fallback = tmp.path().join("fallback-root/cache");
    let run = |root: &str| {
        let out = command(&tmp)
            .env("CODEX_HOME", tmp.path().join(root))
            .env("CHAT_HISTORY_TRACE", "1")
            .args(["search", "uniquecli", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stderr).unwrap()
    };
    run("a");
    run("b");
    fs::set_permissions(&home, fs::Permissions::from_mode(0o500)).unwrap();
    let stderr = run("b");
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(stderr.contains("cache_root=fallback"), "{stderr}");
    assert!(
        stderr.contains("existing=1") && stderr.contains("parse=0"),
        "{stderr}"
    );
    assert!(!fallback.join(INDEX_FILENAME).exists());
}

/// Every passage has the row ranking reads, agreeing with its message, and
/// there are no others. Returns how many there are.
fn assert_candidates_match_passages(dir: &std::path::Path) -> i64 {
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    let passages = count(&conn, "SELECT count(*) FROM passages");
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM candidates c
             JOIN passages p ON p.id = c.id AND p.message_id = c.message_id
             JOIN messages m ON m.id = c.message_id
              AND m.session_id = c.session_id AND m.ordinal = c.ordinal"
        ),
        passages
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM candidates"), passages);
    passages
}

#[test]
fn ranking_rows_follow_passages_through_growth_rewrites_and_removal() {
    let quiet = || std::thread::sleep(std::time::Duration::from_millis(2100));
    let tmp = TempDir::new().unwrap();
    let long = "gannet ".repeat(900);
    let mut corpus = vec![
        transcript(&tmp, "kept", &["first gannet", long.as_str()]),
        transcript(&tmp, "removed", &["another gannet"]),
    ];
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    index.sync(&corpus, false).unwrap();
    let built = assert_candidates_match_passages(&dir);
    assert!(built > 5, "the long message has several passages: {built}");

    let file = std::path::PathBuf::from(&corpus[0].file);
    write_messages(&file, &["first gannet", long.as_str(), "appended puffin"]);
    quiet();
    index.sync(&corpus, false).unwrap();
    assert_eq!(assert_candidates_match_passages(&dir), built + 1);
    assert_eq!(search(&mut index, &corpus, "puffin", 10).len(), 1);

    corpus[0].summary = "A new title".into();
    write_messages(&file, &["rewritten razorbill"]);
    quiet();
    index.sync(&corpus, false).unwrap();
    assert_candidates_match_passages(&dir);
    assert_eq!(search(&mut index, &corpus, "razorbill", 10).len(), 1);

    let removed = corpus.pop().unwrap();
    fs::remove_file(&removed.file).unwrap();
    assert_eq!(index.sync(&corpus, false).unwrap().removed, 1);
    assert_eq!(assert_candidates_match_passages(&dir), 2);
}

#[test]
fn a_stored_session_record_stays_small_whatever_text_the_session_carries() {
    let tmp = TempDir::new().unwrap();
    let mut session = transcript(&tmp, "wordy", &["short message"]);
    session.summary = format!("Longtitle {}", "summary words ".repeat(100));
    session.first_prompt = "Longprompt words ".repeat(18);
    let mut corpus = vec![session];
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let dir = tmp.path().join("index");
    let mut index = Bm25Backend::open(Some(&dir)).unwrap();
    index.sync(&corpus, false).unwrap();
    let conn = rusqlite::Connection::open(dir.join(INDEX_FILENAME)).unwrap();
    let record: String = conn
        .query_row("SELECT fingerprint FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert!(record.len() < 300, "{} bytes: {record}", record.len());
    // It still notices both an unchanged session and changed metadata.
    assert_eq!(index.sync(&corpus, false).unwrap().unchanged, 1);
    corpus[0].summary = "Renamed guillemot".into();
    assert_eq!(index.sync(&corpus, false).unwrap().updated, 1);
    assert_eq!(search(&mut index, &corpus, "guillemot", 10).len(), 1);
    assert!(search(&mut index, &corpus, "longtitle", 10).is_empty());
}
