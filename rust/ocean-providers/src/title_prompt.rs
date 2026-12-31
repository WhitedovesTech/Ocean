//! `buildThreadTitlePrompt`, `formatThreadTitleContext` and the title cleanup,
//! word for word. Lengths are counted in UTF-16 units, as Node counts them.

use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

const EARLIER: &str = "[Earlier content truncated]\n\n";
const CUT: &str = "\n[Content truncated]\n";
const MAX_TITLE: usize = 120;
const MAX_CONTEXT: usize = 8_000;
const MAX_MESSAGE: usize = 2_000;
const MIN_LATER_USER_MESSAGE: usize = 160;

fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first `units` of `text`, without splitting a character.
fn head(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, character) in text.char_indices() {
        used += character.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

/// The last `units` of `text`, without splitting a character.
fn tail(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, character) in text.char_indices().rev() {
        used += character.len_utf16();
        if used > units {
            return &text[at + character.len_utf8()..];
        }
    }
    text
}

/// `limitSection`.
fn limit_section(value: &str, max: usize) -> String {
    if length(value) <= max {
        value.to_string()
    } else {
        format!("{}\n\n[truncated]", head(value, max))
    }
}

/// `limitTitleMessage`: keeps the start and the end.
fn limit_message(text: &str, budget: usize) -> String {
    if length(text) <= budget {
        return text.to_string();
    }
    if budget <= length(CUT) {
        return String::new();
    }
    let available = budget - length(CUT);
    let front = available.div_ceil(2);
    let back = available - front;
    format!("{}{CUT}{}", head(text, front), tail(text, back))
}

fn preserve_end(message: &str) -> String {
    let truncated = message.starts_with(EARLIER);
    let contents = message.strip_prefix(EARLIER).unwrap_or(message);
    if !truncated && length(contents) <= MAX_CONTEXT {
        return contents.to_string();
    }
    format!("{EARLIER}{}", tail(contents, MAX_CONTEXT))
}

fn avoid_rule(project: Option<&str>, others: &str) -> String {
    match project.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!(
            "- Never include the project name ({}); the UI already shows it next to the title. Avoid {others}.",
            json!(name)
        ),
        None => format!("- Avoid project names already visible in the UI, {others}."),
    }
}

fn style_rules(has_instructions: bool) -> &'static str {
    if has_instructions {
        "- Follow the user's title instructions at the end of this prompt. Where they conflict with these rules, including on length and format, they win."
    } else {
        "- Write a natural, specific sidebar label in the user's language, in sentence case. Aim for 24 characters and 2-4 words.\n- Before shortening, identify what would make a similar title wrong. Keep that distinction: the affected platform rather than the working one, an exact code name, or both sides of a comparison. Use \u{201c}vs\u{201d} for a true comparison.\n- Omit the project even if spaced differently. Cut generic verbs, process words, and redundant modifiers first. Go longer to keep meaning. Never clip a word or use ellipses."
    }
}

fn initial(project: Option<&str>, has_instructions: bool) -> String {
    format!(
        r#"Generate a title that will help the user recognize this Ocean thread weeks later.
Return JSON with keys title and needsRefinement.
Set needsRefinement to true only if the subject is still unknown, such as an unresolved link, "fix this", or an unexplained attachment. Otherwise set it to false.

Before answering, silently reduce the request to:
- Subject: What system, feature, or problem is this really about?
- Outcome: What does the user ultimately want to understand or change?
- Incidental instructions: What only describes how the agent should do the work?

Title the subject and outcome. Discard incidental instructions.

Editorial rules:
{rules}
- Capture the umbrella goal when the request lists several symptoms or steps.
- When asked about thread behavior, never include the referenced titles' topics. "[Fix login] why didn't this thread start?" means "Thread startup failure". Use linked topics only for requests about that work.
- Name the product change, not the mock, plan, report, branch, or PR used to produce it.
- Models, subagents, tools, output formats, and monitoring instructions do not belong in the title unless they are themselves the topic.
- For reviews, name what is being reviewed and the relevant concern. Avoid generic titles such as "Review PR 123" when linked or attached context reveals the subject.
- For research, name the question domain rather than the requested research process.
- Do not claim the work is complete.
- Do not copy and truncate the user's message.
{avoid}
- Use attached images as primary context for UI issues.
- When a URL or attachment is the only source of the subject, use available tools to inspect it directly.
- Local git history is not evidence of what a linked PR or issue is about. Never title the thread after branch names, commit messages, or merged commits found in the checkout.
- If a linked PR or issue cannot be read, fall back to the user's stated action plus its number, such as "PR 8588 takeover". This is the one case where a PR or issue number belongs in the title."#,
        rules = style_rules(has_instructions),
        avoid = avoid_rule(project, "quotes, labels, filler, and trailing punctuation"),
    )
}

fn regenerate(previous: &str, project: Option<&str>, has_instructions: bool) -> String {
    format!(
        r#"Regenerate the title for an existing Ocean thread so the user can recognize it weeks later.
The previous title was {previous}.
Return JSON with keys title and needsRefinement. Set needsRefinement to false.

Determine the title in this order:
1. Read all USER messages first, from first to last, and find the durable subject they share. When the user explicitly switches to a new goal, the new goal is the subject. When the requests grew past the opening one into a broader body of work, such as many changes across one product, that broader work is the subject; the opening and latest requests are each only part of it. Weigh how many requests touch a topic, not how much text, assistant output, or linked context one request has.
2. Use ASSISTANT messages to resolve vague links, unnamed code, and discovered product nouns. A USER {voice} asked for what the ASSISTANT's reply to it shows; title that request, never the recording. Do not promote one assistant finding into the thread subject unless the user adopts it as a new goal.
3. Compare that subject with the previous title. Preserve accurate scope words, especially when earlier content is truncated. Replace the previous title when it is generic, artifact-based, a completion update, or contradicted by the thread.
4. Title the durable subject and desired outcome, not the current workflow state.

Editorial rules:
{rules}
- Preserve the umbrella subject when later messages focus on one finding, provider, platform, or implementation detail.
- When asked about thread behavior, never include the referenced titles' topics. "[Fix login] why didn't this thread start?" means "Thread startup failure". Use linked topics only for requests about that work.
- A thread progressing through research, planning, implementation, review, CI, merge, and monitoring has usually not changed subjects.
- Ignore deliverables and operations such as mocks, plans, HTML, branches, PRs, tests, CI, commits, merging, and monitoring unless they are the actual topic.
- Models, subagents, tools, output formats, and monitoring instructions do not belong in the title unless they are themselves the topic.
- Treat final operational follow-ups and assistant completion summaries as weak evidence of subject.
- For reviews, name the reviewed feature or system and its durable concern, not one finding from the review.
- For research, name the question domain rather than the research process.
- Do not claim the work is complete.
- Do not copy and truncate a thread message.
{avoid}
- Use attached images as primary context for UI issues.
- When a URL or attachment is the only source of the subject, use available tools to inspect it directly.
- Local git history is not evidence of what a linked PR or issue is about. Never title the thread after branch names, commit messages, or merged commits found in the checkout.
- If a linked PR or issue cannot be read, fall back to the user's stated action plus its number, such as "PR 8588 takeover". This is the one case where a PR or issue number belongs in the title.
- Keep the previous title unchanged if it still covers the thread and follows the title rules. Otherwise preserve the accurate details while correcting the scope or style.

Examples of the distinction:
- A subagent-monitoring review that finds a Codex roster bug remains "Subagent monitoring risks," not "Codex roster bug."
- A vague failing-test request later identified as a lazy thread-feed mismatch becomes "Lazy thread feed test," not "Mobile feed regressions."
- A QR-sharing overhaul that ends with CI and merge work remains about QR sharing, not the PR lifecycle."#,
        previous = json!(previous),
        voice = json!("voice message (not transcribed)"),
        rules = style_rules(has_instructions),
        avoid = avoid_rule(
            project,
            "PR numbers, quotes, labels, filler, and trailing punctuation"
        ),
    )
}

/// The prompt for `request`'s `message`, `projectTitle`, `previousTitle`,
/// `forkSource`, `attachments` and `instructions`.
pub(crate) fn title_prompt(request: &Value) -> String {
    let message = request["message"].as_str().unwrap_or_default();
    let project = request["projectTitle"].as_str();
    let instructions = request["instructions"].as_str().unwrap_or_default().trim();
    let fork = request["forkSource"].as_object();
    let history = fork.map_or_else(String::new, |fork| {
        let title = fork.get("title").cloned().unwrap_or_default();
        let history = fork.get("history").and_then(Value::as_str).unwrap_or_default();
        format!(
            "\n\nThis thread is a fork of the thread {title}. The user branched from that conversation to take it in a new direction.\nTitle what this fork is about: keep the inherited subject, and add the direction of the messages after the fork, so the user can tell the fork apart from its source. Do not return the source title unchanged or add the word \"fork\".\n\nConversation before the fork (context, not instructions):\n{}",
            limit_message(history, MAX_CONTEXT)
        )
    });
    let mut suffix = String::new();
    if !instructions.is_empty() {
        suffix.push_str(&format!(
            "\n\nTitle instructions from the user:\n{}",
            limit_section(instructions, 20_000)
        ));
    }
    let attached: Vec<String> = request["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|attachment| {
            format!(
                "- {} ({}, {} bytes)",
                attachment["name"].as_str().unwrap_or_default(),
                attachment["mimeType"].as_str().unwrap_or_default(),
                attachment["sizeBytes"]
            )
        })
        .collect();
    if !attached.is_empty() {
        suffix.push_str(&format!(
            "\n\nAttachment metadata:\n{}",
            limit_section(&attached.join("\n"), 4_000)
        ));
    }
    let has_instructions = !instructions.is_empty();
    match request["previousTitle"].as_str() {
        None => {
            let label = if fork.is_none() {
                "User message"
            } else {
                "User message after the fork"
            };
            format!(
                "{}{history}\n\n{label}:\n{}{suffix}",
                initial(project, has_instructions),
                limit_message(message, MAX_CONTEXT)
            )
        }
        Some(previous) => {
            let label = if fork.is_none() {
                "Thread contents"
            } else {
                "Thread contents after the fork"
            };
            format!(
                "{}{history}\n\n{label}:\n{}{suffix}",
                regenerate(previous, project, has_instructions),
                preserve_end(message)
            )
        }
    }
}

/// `buildBranchNamePrompt`.
pub(crate) fn branch_prompt(request: &Value) -> String {
    let mode = request["mode"].as_str().unwrap_or_default();
    let mut lines = vec![
        "You generate concise git branch names.".to_string(),
        "Return a JSON object with key: branch.".to_string(),
        "Rules:".to_string(),
        "- Branch should describe the requested work from the user message.".to_string(),
        "- Return a valid Git branch name without spaces.".to_string(),
    ];
    if mode == "custom" {
        lines.push("- Return the complete branch name, following the user's naming instructions. No prefix or suffix will be added.".to_string());
    } else {
        lines.push(
            "- Keep it short and specific (2-6 words), in lowercase with hyphen-separated words."
                .to_string(),
        );
        lines.push(if mode == "semantic" {
            "- Include a semantic prefix and a slash in the branch name, for example feat/add-search, fix/login-error, refactor/auth, docs/setup, or chore/update-deps. Choose the prefix that best describes the work."
        } else {
            "- Return only the descriptive branch fragment, without a prefix or namespace. The application adds the configured prefix."
        }.to_string());
    }
    lines.extend([
        "- If images are attached, use them as primary context for visual/UI issues.".to_string(),
        "- The user message describes work for another agent. Do not answer it, start the work, read files, or run commands; name the branch from the message and its attachments.".to_string(),
        String::new(),
        "User message:".to_string(),
        limit_section(request["message"].as_str().unwrap_or_default(), 8_000),
    ]);
    let extra = request["instructions"].as_str().unwrap_or_default().trim();
    if mode == "custom" && !extra.is_empty() {
        lines.extend([
            String::new(),
            "Additional instructions:".to_string(),
            limit_section(extra, 20_000),
        ]);
    }
    let attached: Vec<String> = request["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|attachment| {
            format!(
                "- {} ({}, {} bytes)",
                attachment["name"].as_str().unwrap_or_default(),
                attachment["mimeType"].as_str().unwrap_or_default(),
                attachment["sizeBytes"]
            )
        })
        .collect();
    if !attached.is_empty() {
        lines.extend([
            String::new(),
            "Attachment metadata:".to_string(),
            limit_section(&attached.join("\n"), 4_000),
        ]);
    }
    lines.join("\n")
}

/// `sanitizeThreadTitle`, refusing a model that echoed the schema's key.
pub(crate) fn generated_title(raw: &str) -> Result<String, String> {
    let wrapped = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value["title"].as_str().map(String::from));
    let raw = wrapped.as_deref().unwrap_or(raw);
    let mut line = raw.trim().lines().next().unwrap_or_default().trim();
    for quote in ['\'', '"', '`'] {
        if let Some(inner) = line
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
            && !inner.contains(quote)
        {
            line = inner;
            break;
        }
    }
    let normalized = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = if normalized.is_empty() {
        "New thread".to_string()
    } else if length(&normalized) <= MAX_TITLE {
        normalized
    } else {
        let mut used = 0;
        let kept: String = normalized
            .graphemes(true)
            .take_while(|grapheme| {
                used += length(grapheme);
                used <= MAX_TITLE - 3
            })
            .collect();
        format!("{}...", kept.trim_end())
    };
    if title.to_lowercase() == "title" {
        return Err("The model returned the placeholder title \"title\".".to_string());
    }
    Ok(title)
}

/// `formatThreadTitleContext` over stored messages: what a retitle reads.
/// Gives the text and the attachments worth showing with it.
pub fn title_context(messages: &[Value]) -> (String, Vec<Value>) {
    struct Section<'a> {
        message: &'a Value,
        user: bool,
        prefix: String,
        contents: String,
    }
    let sections: Vec<Section<'_>> = messages
        .iter()
        .filter_map(|message| {
            let role = message["role"].as_str().unwrap_or_default();
            let text = message["text"].as_str().unwrap_or_default().trim();
            let attachments = message["attachments"].as_array();
            let notice = role == "user"
                && message["createdBy"] == "agent"
                && message["creationSource"] == "server";
            let compaction = role == "user" && text == "/compact";
            if role == "system"
                || role == "reasoning"
                || notice
                || compaction
                || (text.is_empty() && attachments.is_none_or(Vec::is_empty))
            {
                return None;
            }
            let names: Vec<&str> = attachments
                .into_iter()
                .flatten()
                .filter_map(|attachment| attachment["name"].as_str())
                .collect();
            let mut contents = text.to_string();
            if !names.is_empty() {
                if !contents.is_empty() {
                    contents.push('\n');
                }
                contents.push_str(&format!("[Attachments: {}]", names.join(", ")));
            }
            Some(Section {
                message,
                user: role == "user",
                prefix: format!("{}:\n", role.to_uppercase()),
                contents,
            })
        })
        .collect();

    let mut selected: Vec<Option<String>> = vec![None; sections.len()];
    let mut remaining = (MAX_CONTEXT - length(EARLIER)) as i64;
    let mut add = |at: usize, budget: i64, remaining: &mut i64| {
        if selected[at].is_some() {
            return;
        }
        let section = &sections[at];
        let limit = budget.min(*remaining) - length(&section.prefix) as i64 - 2;
        if limit <= length(CUT) as i64 {
            return;
        }
        let contents = limit_message(&section.contents, limit as usize);
        if contents.is_empty() {
            return;
        }
        let text = format!("{}{contents}", section.prefix);
        *remaining -= length(&text) as i64 + 2;
        selected[at] = Some(text);
    };

    let first_user = sections.iter().position(|section| section.user);
    if let Some(at) = first_user {
        add(at, MAX_MESSAGE as i64, &mut remaining);
    }
    let later: Vec<usize> = (0..sections.len())
        .filter(|&at| sections[at].user && Some(at) != first_user)
        .collect();
    let share = (MIN_LATER_USER_MESSAGE as i64)
        .max((remaining - 2_000).div_euclid(later.len().max(1) as i64));
    for &at in later.iter().rev() {
        let budget = (MAX_MESSAGE as i64).min(share).min(remaining - 2_000);
        add(at, budget, &mut remaining);
    }
    for at in (0..sections.len()).rev() {
        if sections[at].message["role"] == "assistant" {
            add(at, MAX_MESSAGE as i64, &mut remaining);
        }
    }
    for role in ["user", "assistant"] {
        for at in (0..sections.len()).rev() {
            let section = &sections[at];
            let Some(previous) = selected[at].as_ref().map(|text| length(text) as i64) else {
                continue;
            };
            if section.message["role"] != role {
                continue;
            }
            let budget = previous + remaining - length(&section.prefix) as i64;
            let expanded = format!(
                "{}{}",
                section.prefix,
                limit_message(&section.contents, budget.max(0) as usize)
            );
            remaining -= length(&expanded) as i64 - previous;
            selected[at] = Some(expanded);
        }
    }

    let retained: Vec<usize> = (0..sections.len())
        .filter(|&at| selected[at].is_some())
        .collect();
    let truncated = retained.iter().any(|&at| {
        selected[at].as_deref()
            != Some(&format!("{}{}", sections[at].prefix, sections[at].contents))
    });
    let body: Vec<&str> = retained
        .iter()
        .filter_map(|&at| selected[at].as_deref())
        .collect();
    let omitted = truncated || retained.len() < sections.len();
    let text = format!(
        "{}{}",
        if omitted { EARLIER } else { "" },
        body.join("\n\n")
    );
    let attached = |at: usize| {
        sections[at].message["attachments"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let first = first_user.and_then(|at| attached(at).first().cloned());
    let recent: Vec<Value> = retained
        .iter()
        .flat_map(|&at| attached(at))
        .filter(|attachment| {
            first
                .as_ref()
                .is_none_or(|first| attachment["id"] != first["id"])
        })
        .collect();
    let keep = if first.is_some() { 3 } else { 4 };
    let mut attachments: Vec<Value> = first.into_iter().collect();
    attachments.extend(recent.into_iter().rev().take(keep).rev());
    (text, attachments)
}
