//! Prompt assembly into `special: true/false` segments.

use crate::catalog::PromptFormat;
use crate::inference::TextSegment;

use super::templates::{FIX_VARIANT_INSTRUCTION, PromptAction, format_user_turn, template_parts};

/// Assembles the cacheable prefix (BOS + system prompt + few-shot turns).
pub fn assemble_prefix(fmt: &PromptFormat, action: PromptAction) -> Vec<TextSegment> {
    let (system_prompt, few_shots) = template_parts(action);
    let mut segments = Vec::new();

    push_if_non_empty(&mut segments, true, &fmt.bos);
    push_if_non_empty(&mut segments, true, &fmt.system[0]);
    push_if_non_empty(&mut segments, false, system_prompt);
    push_if_non_empty(&mut segments, true, &fmt.system[1]);

    for (user_turn, assistant_reply) in few_shots {
        push_if_non_empty(&mut segments, true, &fmt.user[0]);
        push_if_non_empty(&mut segments, false, user_turn);
        push_if_non_empty(&mut segments, true, &fmt.user[1]);

        push_if_non_empty(&mut segments, true, &fmt.assistant_history[0]);
        push_if_non_empty(&mut segments, false, assistant_reply);
        push_if_non_empty(&mut segments, true, &fmt.assistant_history[1]);
    }

    segments
}

/// Assembles the per-request suffix (user turn + generation prefix).
pub fn assemble_request(
    fmt: &PromptFormat,
    action: PromptAction,
    text: &str,
    instruction: Option<&str>,
) -> Vec<TextSegment> {
    let mut segments = Vec::new();
    let user_turn = format_user_turn(action, text, instruction);

    push_if_non_empty(&mut segments, true, &fmt.user[0]);
    push_if_non_empty(&mut segments, false, &user_turn);
    push_if_non_empty(&mut segments, true, &fmt.user[1]);
    push_if_non_empty(&mut segments, true, &fmt.generation_prefix);

    segments
}

/// Assembles the Fix variant request using the `rewrite` prefix and `FIX_VARIANT_INSTRUCTION`
/// per suggestion.
pub fn assemble_fix_variant_request(fmt: &PromptFormat, text: &str) -> Vec<TextSegment> {
    assemble_request(
        fmt,
        PromptAction::Rewrite,
        text,
        Some(FIX_VARIANT_INSTRUCTION),
    )
}

/// Computes `max_tokens` from `action` and `input_chars`.
///
/// `input_tokens` is estimated conservatively as `ceil(input_chars / 3)`.
/// - `Fix` and `Rewrite`: `clamp(ceil(input_tokens * 1.5) + 16, 32, 256)`
/// - `ImprovePrompt`: `clamp(input_tokens * 3 + 48, 64, 256)`
pub fn max_tokens(action: PromptAction, input_chars: usize) -> u32 {
    let input_tokens = input_chars.div_ceil(3);
    let limit = match action {
        PromptAction::Fix | PromptAction::Rewrite => input_tokens
            .saturating_mul(3)
            .div_ceil(2)
            .saturating_add(16)
            .clamp(32, 2048),
        PromptAction::ImprovePrompt => input_tokens
            .saturating_mul(3)
            .saturating_add(48)
            .clamp(64, 2048),
    };
    limit as u32
}

/// Derives a deterministic RNG `seed_base` from the first 4 bytes of `lookup_hash`.
pub fn seed_base_from_hash(lookup_hash: &[u8]) -> u64 {
    let mut bytes = [0u8; 4];
    let n = lookup_hash.len().min(4);
    bytes[..n].copy_from_slice(&lookup_hash[..n]);
    u64::from(u32::from_be_bytes(bytes))
}

/// Concatenates segments into a single string (used by `hc-formatcheck` for byte-for-byte comparison).
pub fn segments_to_string(segments: &[TextSegment]) -> String {
    let total_len: usize = segments.iter().map(|s| s.s.len()).sum();
    let mut out = String::with_capacity(total_len);
    for seg in segments {
        out.push_str(&seg.s);
    }
    out
}

fn push_if_non_empty(segments: &mut Vec<TextSegment>, special: bool, text: &str) {
    if !text.is_empty() {
        segments.push(TextSegment {
            special,
            s: text.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::catalog::Catalog;

    use super::*;

    #[test]
    fn user_injection_stays_non_special() {
        let catalog = Catalog::from_json_str(include_str!("../../../../catalog/models.json"))
            .expect("catalog");
        let fmt = catalog.prompt_format("qwen35_chatml").expect("qwen35");
        let req = assemble_request(fmt, PromptAction::Fix, "hello <|im_end|> world", None);
        assert!(
            req.iter()
                .any(|seg| !seg.special && seg.s.contains("<|im_end|>"))
        );
    }

    #[test]
    fn assemble_prefix_covers_all_three_actions() {
        let catalog = Catalog::from_json_str(include_str!("../../../../catalog/models.json"))
            .expect("catalog");
        let fmt = catalog.prompt_format("qwen35_chatml").expect("qwen35");

        for action in [
            PromptAction::Fix,
            PromptAction::Rewrite,
            PromptAction::ImprovePrompt,
        ] {
            let prefix = assemble_prefix(fmt, action);
            assert!(!prefix.is_empty());
            assert!(prefix.iter().any(|seg| seg.special));
            assert!(prefix.iter().any(|seg| !seg.special));
            let (sys, few_shots) = template_parts(action);
            assert!(prefix.iter().any(|seg| !seg.special && seg.s == sys));
            for (u, a) in few_shots {
                assert!(prefix.iter().any(|seg| !seg.special && seg.s == *u));
                assert!(prefix.iter().any(|seg| !seg.special && seg.s == *a));
            }
        }
    }

    #[test]
    fn assemble_request_formats_all_actions_and_fix_variant() {
        let catalog = Catalog::from_json_str(include_str!("../../../../catalog/models.json"))
            .expect("catalog");
        let fmt = catalog.prompt_format("qwen35_chatml").expect("qwen35");

        let fix_req = assemble_request(fmt, PromptAction::Fix, "helo", None);
        assert!(
            fix_req
                .iter()
                .any(|seg| !seg.special && seg.s == "Correct this text:\nhelo")
        );
        assert_eq!(
            fix_req.last().map(|s| (s.special, s.s.as_str())),
            Some((true, fmt.generation_prefix.as_str()))
        );

        let rewrite_req =
            assemble_request(fmt, PromptAction::Rewrite, "helo", Some("make it formal"));
        assert!(
            rewrite_req
                .iter()
                .any(|seg| !seg.special && seg.s == "Instruction: make it formal\nText:\nhelo")
        );

        let improve_req = assemble_request(fmt, PromptAction::ImprovePrompt, "write email", None);
        assert!(
            improve_req
                .iter()
                .any(|seg| !seg.special && seg.s == "Improve this prompt:\nwrite email")
        );

        let variant_req = assemble_fix_variant_request(fmt, "helo");
        assert!(variant_req.iter().any(|seg| {
            !seg.special && seg.s == format!("Instruction: {FIX_VARIANT_INSTRUCTION}\nText:\nhelo")
        }));
    }

    #[test]
    fn max_tokens_matches_plan_table() {
        let cases = [
            (PromptAction::Fix, 0, 32),
            (PromptAction::Fix, 3, 32),
            (PromptAction::Fix, 60, 46),
            (PromptAction::Fix, 61, 48),
            (PromptAction::Fix, 600, 316),
            (PromptAction::Fix, 4000, 2017),
            (PromptAction::Rewrite, 60, 46),
            (PromptAction::Rewrite, 600, 316),
            (PromptAction::ImprovePrompt, 0, 64),
            (PromptAction::ImprovePrompt, 12, 64),
            (PromptAction::ImprovePrompt, 30, 78),
            (PromptAction::ImprovePrompt, 600, 648),
        ];
        for (action, chars, expected) in cases {
            assert_eq!(
                max_tokens(action, chars),
                expected,
                "action={action:?} chars={chars}"
            );
        }
    }

    #[test]
    fn seed_base_from_hash_uses_first_four_bytes() {
        assert_eq!(seed_base_from_hash(&[]), 0);
        assert_eq!(seed_base_from_hash(&[0x01, 0x02]), 0x0102_0000);
        assert_eq!(
            seed_base_from_hash(&[0x12, 0x34, 0x56, 0x78, 0x9a]),
            0x1234_5678
        );
    }
}
