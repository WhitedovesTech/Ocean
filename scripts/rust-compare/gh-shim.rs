//! Stands in for the GitHub CLI in a comparison, and for 1Password's when
//! copied as `op`: records how it was asked and prints the prepared answer.
//! Nothing is sent anywhere.
//!
//! `GH_SHIM_RULES` names a file of `exit code<TAB>arguments<TAB>output` lines
//! (`\n` for a line break); without a matching line the command fails. Without
//! rules, `GH_SHIM_JSON` names the file printed for every command.

use std::io::Write;

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `op inject` reads its references from a temporary file of its own name.
    let template = args
        .iter()
        .position(|arg| arg == "-i")
        .and_then(|at| args.get(at + 1))
        .map(|path| std::fs::read_to_string(path).unwrap_or_default());
    let joined = match &template {
        Some(_) => args[..args.len() - 1].join(" "),
        None => args.join(" "),
    };
    if let Some(log) = std::env::var_os("GH_SHIM_LOG") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?;
        // Only made-up tokens reach a comparison.
        let settings: Vec<String> = [
            "GH_TOKEN",
            "GH_HOST",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
            "GH_PROMPT_DISABLED",
            "GH_DEBUG",
        ]
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|value| format!("{name}={value}")))
        .collect();
        // The separator is made up anew for each run.
        let asked = template.as_deref().map(|template| {
            let separator = template
                .split("}}")
                .nth(1)
                .and_then(|rest| rest.split("{{").next())
                .unwrap_or_default();
            template.replace(separator, "<separator>")
        });
        let asked = asked.map_or_else(String::new, |asked| format!(" {asked}"));
        // One write, so two stand-ins cannot interleave their lines.
        let line = format!("{joined}{asked}\t{}\n", settings.join(" "));
        file.write_all(line.as_bytes())?;
    }
    if let Some(rules) = std::env::var_os("GH_SHIM_RULES") {
        let rules = std::fs::read_to_string(rules)?;
        if let Some(mut filled) = template {
            // Each reference is answered by the rule for reading it alone.
            let asked = format!("{} ", args[..args.len() - 2].join(" ")).replace("inject", "read");
            for line in rules.lines() {
                let mut parts = line.splitn(3, '\t');
                let (Some("0"), Some(wanted), Some(output)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                if let Some(reference) = wanted
                    .strip_prefix(&asked)
                    .and_then(|rest| rest.strip_prefix("--no-newline "))
                {
                    filled = filled.replace(&format!("{{{{ {reference} }}}}"), output);
                }
            }
            if filled.contains("{{") {
                std::process::exit(1);
            }
            std::io::stdout().write_all(filled.as_bytes())?;
            return Ok(());
        }
        for line in rules.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(code), Some(wanted), Some(output)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if wanted == joined {
                std::io::stdout().write_all(output.replace("\\n", "\n").as_bytes())?;
                std::process::exit(code.parse().unwrap_or(1));
            }
        }
        std::process::exit(1);
    }
    if let Some(answer) = std::env::var_os("GH_SHIM_JSON") {
        std::io::stdout().write_all(&std::fs::read(answer)?)?;
    }
    Ok(())
}
