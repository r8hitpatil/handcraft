//! Writing actions and validated assist requests.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::constant::{MAX_INPUT_CHARS, MAX_INSTRUCTION_CHARS};
use crate::prompt::PromptAction;
use crate::text::UserText;

/// Supported writing assistant actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Minimal spelling, grammar, and punctuation correction.
    Fix,
    /// Rewrite according to a user instruction.
    Rewrite,
    /// Turn a rough prompt into a clear, professional one.
    ImprovePrompt,
}

impl Action {
    /// Returns the database `CHECK` / protocol string for this action.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fix => "fix",
            Self::Rewrite => "rewrite",
            Self::ImprovePrompt => "improve_prompt",
        }
    }

    /// Converts this action into the corresponding [`PromptAction`].
    pub const fn to_prompt_action(self) -> PromptAction {
        match self {
            Self::Fix => PromptAction::Fix,
            Self::Rewrite => PromptAction::Rewrite,
            Self::ImprovePrompt => PromptAction::ImprovePrompt,
        }
    }
}

impl From<Action> for PromptAction {
    fn from(action: Action) -> Self {
        action.to_prompt_action()
    }
}

/// Validation errors for [`AssistRequest`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ActionError {
    /// Input text was empty or whitespace-only.
    #[error("Enter or select some text first.")]
    EmptyText,

    /// Input text exceeded [`MAX_INPUT_CHARS`].
    #[error("Text is too long ({chars} characters; maximum is {max}).")]
    TextTooLong {
        /// Actual character count.
        chars: usize,
        /// Maximum allowed character count.
        max: usize,
    },

    /// A rewrite request was missing a non-blank instruction.
    #[error("Enter a rewrite instruction.")]
    MissingInstruction,

    /// Rewrite instruction exceeded [`MAX_INSTRUCTION_CHARS`].
    #[error("Instruction is too long ({chars} characters; maximum is {max}).")]
    InstructionTooLong {
        /// Actual character count.
        chars: usize,
        /// Maximum allowed character count.
        max: usize,
    },
}

/// Validated request to perform a writing action on user text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistRequest {
    /// Writing action to perform.
    pub action: Action,
    /// User-provided input text.
    pub text: UserText,
    /// Optional rewrite instruction (required when `action` is [`Action::Rewrite`]).
    pub instruction: Option<UserText>,
    /// When `true`, only the single primary result is produced (no variants).
    pub primary_only: bool,
    /// When `true`, skip the offline English check (an API model handles any language).
    pub skip_language_gate: bool,
}

impl AssistRequest {
    /// Creates and validates a new [`AssistRequest`].
    pub fn new(
        action: Action,
        text: UserText,
        instruction: Option<UserText>,
    ) -> Result<Self, ActionError> {
        let req = Self {
            action,
            text,
            instruction,
            primary_only: false,
            skip_language_gate: false,
        };
        req.validate()?;
        Ok(req)
    }

    /// Restricts the request to the single primary result (used by auto mode).
    pub fn primary_only(mut self) -> Self {
        self.primary_only = true;
        self
    }

    /// Lets the engine judge the language itself instead of the offline dictionary check.
    pub fn trust_language(mut self) -> Self {
        self.skip_language_gate = true;
        self
    }

    /// Validates input length, non-blankness, and action-specific instruction rules.
    pub fn validate(&self) -> Result<(), ActionError> {
        if self.text.is_blank() {
            return Err(ActionError::EmptyText);
        }

        let text_chars = self.text.char_len();
        if text_chars > MAX_INPUT_CHARS {
            return Err(ActionError::TextTooLong {
                chars: text_chars,
                max: MAX_INPUT_CHARS,
            });
        }

        match self.action {
            Action::Rewrite => {
                let instr = self
                    .instruction
                    .as_ref()
                    .filter(|s| !s.is_blank())
                    .ok_or(ActionError::MissingInstruction)?;
                let instr_chars = instr.char_len();
                if instr_chars > MAX_INSTRUCTION_CHARS {
                    return Err(ActionError::InstructionTooLong {
                        chars: instr_chars,
                        max: MAX_INSTRUCTION_CHARS,
                    });
                }
            }
            Action::Fix | Action::ImprovePrompt => {
                if let Some(instr) = &self.instruction {
                    let instr_chars = instr.char_len();
                    if instr_chars > MAX_INSTRUCTION_CHARS {
                        return Err(ActionError::InstructionTooLong {
                            chars: instr_chars,
                            max: MAX_INSTRUCTION_CHARS,
                        });
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_as_str_matches_db_check_values() {
        assert_eq!(Action::Fix.as_str(), "fix");
        assert_eq!(Action::Rewrite.as_str(), "rewrite");
        assert_eq!(Action::ImprovePrompt.as_str(), "improve_prompt");
    }

    #[test]
    fn action_serde_uses_snake_case() {
        let json = serde_json::to_string(&Action::ImprovePrompt).expect("serialize");
        assert_eq!(json, "\"improve_prompt\"");
        let parsed: Action = serde_json::from_str("\"rewrite\"").expect("deserialize");
        assert_eq!(parsed, Action::Rewrite);
    }

    #[test]
    fn request_rejects_text_over_limit() {
        let over = "a".repeat(MAX_INPUT_CHARS + 1);
        let err = AssistRequest::new(Action::Fix, UserText::new(over), None)
            .expect_err("text over MAX_INPUT_CHARS must fail");
        assert_eq!(
            err,
            ActionError::TextTooLong {
                chars: MAX_INPUT_CHARS + 1,
                max: MAX_INPUT_CHARS,
            }
        );
    }

    #[test]
    fn request_rejects_blank_text() {
        let err = AssistRequest::new(Action::Fix, UserText::new("   \n\t "), None)
            .expect_err("blank text must fail");
        assert_eq!(err, ActionError::EmptyText);
    }

    #[test]
    fn rewrite_requires_instruction() {
        let err_none = AssistRequest::new(Action::Rewrite, UserText::new("hello world"), None)
            .expect_err("rewrite without instruction must fail");
        assert_eq!(err_none, ActionError::MissingInstruction);

        let err_blank = AssistRequest::new(
            Action::Rewrite,
            UserText::new("hello world"),
            Some(UserText::new("   ")),
        )
        .expect_err("rewrite with blank instruction must fail");
        assert_eq!(err_blank, ActionError::MissingInstruction);
    }

    #[test]
    fn rewrite_rejects_instruction_over_limit() {
        let over = "b".repeat(MAX_INSTRUCTION_CHARS + 1);
        let err = AssistRequest::new(
            Action::Rewrite,
            UserText::new("hello world"),
            Some(UserText::new(over)),
        )
        .expect_err("instruction over limit must fail");
        assert_eq!(
            err,
            ActionError::InstructionTooLong {
                chars: MAX_INSTRUCTION_CHARS + 1,
                max: MAX_INSTRUCTION_CHARS,
            }
        );
    }

    #[test]
    fn valid_requests_pass_validation() {
        let fix = AssistRequest::new(Action::Fix, UserText::new("helo wrld"), None)
            .expect("valid fix request");
        assert_eq!(fix.action, Action::Fix);

        let rewrite = AssistRequest::new(
            Action::Rewrite,
            UserText::new("helo wrld"),
            Some(UserText::new("make it formal")),
        )
        .expect("valid rewrite request");
        assert_eq!(rewrite.action, Action::Rewrite);

        let improve =
            AssistRequest::new(Action::ImprovePrompt, UserText::new("write a poem"), None)
                .expect("valid improve_prompt request");
        assert_eq!(improve.action, Action::ImprovePrompt);
    }
}
