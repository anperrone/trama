//! One prompt in, one answer out: `trama -p "..."`, for scripts and CI.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::json;

use crate::harness::{AgentSpec, Conversation, Harness, RunOptions, TurnEvent, quiet};
use crate::permissions::{Approver, DenyApprover, YoloApprover};
use crate::session;
use crate::workspace::Channel;

/// Runs `prompt` (`-` reads it from stdin) and prints the answer, as text or as one JSON object.
pub async fn run(harness: Arc<Harness>, prompt: String, json: bool, options: RunOptions) -> Result<()> {
    let prompt = if prompt == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("cannot read the prompt from stdin")?;
        text
    } else {
        prompt
    };
    anyhow::ensure!(!prompt.trim().is_empty(), "empty prompt");

    // Nobody is there to confirm: what no allow rule covers is denied, unless --yolo.
    let approver: Arc<dyn Approver> = if options.yolo {
        Arc::new(YoloApprover)
    } else {
        Arc::new(DenyApprover)
    };
    let spec = AgentSpec::new(Channel::Headless, approver).with(options.model, options.plan);
    let id = options.session.unwrap_or_else(session::new_id);
    let mut conversation = Conversation::open(harness, &id, spec)?;

    let mut print = |event: TurnEvent<'_>| {
        if let TurnEvent::Text(delta) = event {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
    };
    let outcome = if json {
        conversation.turn(&prompt, &mut quiet).await
    } else {
        conversation.turn(&prompt, &mut print).await
    };
    let (session, model) = (conversation.session_id().to_owned(), conversation.model().to_owned());
    conversation.close().await;
    let outcome = outcome?;

    if json {
        let report = json!({
            "session": session,
            "model": model,
            "text": outcome.text.trim_end(),
            "stop_reason": outcome.stop_reason,
            "usage": {"input_tokens": outcome.input_tokens, "output_tokens": outcome.output_tokens},
        });
        println!("{report}");
    } else {
        println!();
    }
    Ok(())
}
