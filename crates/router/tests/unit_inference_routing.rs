//! Unit tests extracted from `src/` module `inference::routing`.
//! Source module: `inference::routing`

use bicycle_protocol::v1::ChatMessage;
use bicycle_router::config::RoutingConfig;
use bicycle_router::inference::routing::choose_route;
use bicycle_router::inference::routing::classifier_prompt;
use bicycle_router::inference::routing::intent_grammar;
use bicycle_router::inference::routing::parse_intent;
use bicycle_router::inference::routing::recent_messages;
use bicycle_router::inference::routing::*;

fn config() -> RoutingConfig {
    RoutingConfig {
        enabled: true,
        default_model: "large".into(),
        rules: vec![bicycle_router::config::RoutingRule {
            intent: "small_talk".into(),
            model: "small".into(),
            device: Some("phone-1".into()),
        }],
        ..RoutingConfig::default()
    }
}

#[test]
fn heuristic_covers_the_common_shapes() {
    assert_eq!(heuristic_intent("你好呀"), "small_talk");
    assert_eq!(heuristic_intent("年假有几天？"), "kb_question");
    assert_eq!(heuristic_intent("帮我读一下 notes.txt"), "tool_use");
    assert_eq!(heuristic_intent("cargo test 报错怎么修"), "code");
    assert_eq!(
        heuristic_intent(&"很长的一段话".repeat(500)),
        "long_context"
    );
    assert_eq!(heuristic_intent("   "), "other");
}

#[test]
fn grammar_allows_every_intent() {
    let grammar = intent_grammar();
    assert!(grammar.starts_with("root ::= ("));
    for intent in INTENTS {
        assert!(grammar.contains(&format!("\"{intent}\"")), "{grammar}");
    }
}

#[test]
fn only_exact_labels_parse() {
    assert_eq!(parse_intent("tool_use\n").as_deref(), Some("tool_use"));
    assert_eq!(parse_intent("tool_use please"), None);
    assert_eq!(parse_intent("TOOL_USE"), None);
    assert_eq!(parse_intent(""), None);
}

#[test]
fn rules_win_over_the_default_and_missing_rules_fall_back() {
    let config = config();
    assert_eq!(
        choose_route(&config, "small_talk"),
        Some(("small", Some("phone-1")))
    );
    assert_eq!(choose_route(&config, "code"), Some(("large", None)));

    let empty = RoutingConfig::default();
    assert_eq!(choose_route(&empty, "small_talk"), None);
}

#[test]
fn prompt_lists_the_taxonomy() {
    let prompt = classifier_prompt();
    for intent in INTENTS {
        assert!(prompt.contains(intent), "{prompt}");
    }
}

#[test]
fn tool_selection_keeps_the_protocol_and_the_recent_turns() {
    let messages: Vec<ChatMessage> = (0..8)
        .map(|index| ChatMessage {
            role: if index == 0 { "system" } else { "user" }.to_owned(),
            content: format!("m{index}"),
        })
        .collect();
    let recent = recent_messages(&messages);
    assert_eq!(
        recent
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        vec!["m0", "m4", "m5", "m6", "m7"]
    );
}
