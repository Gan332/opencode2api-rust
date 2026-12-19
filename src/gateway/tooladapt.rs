//! Codex and narrow-support tool adaptation.
//!
//! Codex declares one general executor, `exec_command`, where other agents have
//! dedicated shell and file tools. These adapters bind official OpenCode tools
//! onto `exec_command` (or a client patch tool) and rewrite their arguments into
//! a command the client can run.

use crate::jsonutil::JMap;
use crate::protocol::tools::{fold_tool_name, ArgumentTransform, ToolRenames};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Value};
use std::sync::Arc;

pub fn same_tool_name(left: &str, right: &str) -> bool {
    fold_tool_name(left) == fold_tool_name(right)
}

pub fn is_windows_platform(platform: &str) -> bool {
    match platform.trim().to_ascii_lowercase().as_str() {
        "windows" | "win32" | "windows_nt" => true,
        "" | "unknown" => cfg!(windows),
        _ => false,
    }
}

pub fn bind_exec_command_adapters(renames: &mut ToolRenames, platform: &str) {
    fn bind(
        renames: &mut ToolRenames,
        official: &str,
        client: &str,
        transform: ArgumentTransform,
    ) -> bool {
        let Some(declared) = renames.official(official) else {
            return false;
        };
        if !same_tool_name(&declared, client) {
            return false;
        }
        renames.set_argument_transform(official, transform);
        true
    }
    bind(
        renames,
        "shell",
        "exec_command",
        transform(shell_to_exec_command),
    );
    bind(
        renames,
        "bash",
        "exec_command",
        transform(shell_to_exec_command),
    );
    bind(
        renames,
        "todowrite",
        "update_plan",
        transform(todo_write_to_update_plan),
    );
    bind(
        renames,
        "question",
        "request_user_input",
        transform(question_to_request_user_input),
    );
    bind(
        renames,
        "subagent",
        "spawn_agent",
        transform(subagent_to_spawn_agent),
    );
    bind(
        renames,
        "task",
        "spawn_agent",
        transform(subagent_to_spawn_agent),
    );
    if let Some(declared) = renames.official("patch") {
        if same_tool_name(&declared, "apply_patch") && renames.custom(&declared) {
            renames.set_argument_transform("patch", transform(patch_to_custom_input));
        } else if same_tool_name(&declared, "exec_command") {
            renames.set_argument_transform("patch", transform(patch_to_exec_command));
        }
    }
    bind_native_patch_tools(renames);
    bind_unavailable_adapters(renames, platform);
    if is_windows_platform(platform) {
        bind(
            renames,
            "read",
            "exec_command",
            transform(read_to_exec_command),
        );
        bind(
            renames,
            "write",
            "exec_command",
            transform(write_to_exec_command),
        );
        bind(
            renames,
            "edit",
            "exec_command",
            transform(edit_to_exec_command),
        );
        bind(
            renames,
            "glob",
            "exec_command",
            transform(glob_to_exec_command),
        );
        bind(
            renames,
            "grep",
            "exec_command",
            transform(grep_to_exec_command),
        );
        bind(
            renames,
            "webfetch",
            "exec_command",
            transform(webfetch_to_exec_command),
        );
        bind(
            renames,
            "websearch",
            "exec_command",
            transform(websearch_to_exec_command),
        );
        bind(
            renames,
            "skill",
            "exec_command",
            transform(skill_to_exec_command),
        );
        return;
    }
    bind(
        renames,
        "read",
        "exec_command",
        transform(read_to_shell_command),
    );
    bind(
        renames,
        "write",
        "exec_command",
        transform(write_to_shell_command),
    );
    bind(
        renames,
        "edit",
        "exec_command",
        transform(edit_to_shell_command),
    );
    bind(
        renames,
        "glob",
        "exec_command",
        transform(glob_to_shell_command),
    );
    bind(
        renames,
        "grep",
        "exec_command",
        transform(grep_to_shell_command),
    );
    bind(
        renames,
        "webfetch",
        "exec_command",
        transform(webfetch_to_shell_command),
    );
    bind(
        renames,
        "skill",
        "exec_command",
        transform(skill_to_shell_command),
    );
    bind(
        renames,
        "websearch",
        "exec_command",
        transform(websearch_to_shell_command),
    );
}

fn transform<F>(function: F) -> ArgumentTransform
where
    F: Fn(&str) -> anyhow::Result<String> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn bind_native_patch_tools(renames: &mut ToolRenames) {
    for official in ["write", "edit"] {
        let Some(declared) = renames.official(official) else {
            continue;
        };
        if !is_patch_tool_name(&declared) {
            continue;
        }
        let custom = renames.custom(&declared);
        match official {
            "write" => renames.set_argument_transform(official, write_to_patch_tool(custom)),
            "edit" => renames.set_argument_transform(official, edit_to_patch_tool(custom)),
            _ => {}
        }
    }
}

pub fn is_patch_tool_name(name: &str) -> bool {
    matches!(
        fold_tool_name(name).as_str(),
        "applypatch" | "patch" | "patchfile"
    )
}

fn write_to_patch_tool(custom: bool) -> ArgumentTransform {
    Arc::new(move |raw: &str| {
        let arguments = decode_arguments(raw)?;
        let path = path_argument(&arguments);
        if path.is_empty() {
            return Ok(raw.to_string());
        }
        let content = string_argument(&arguments, "content");
        let mut patch = String::new();
        patch.push_str("*** Begin Patch\n*** Add File: ");
        patch.push_str(&path);
        patch.push('\n');
        for line in shell_lines(&content) {
            patch.push('+');
            patch.push_str(&line);
            patch.push('\n');
        }
        patch.push_str("*** End Patch\n");
        patch_tool_arguments(&patch, custom)
    })
}

fn edit_to_patch_tool(custom: bool) -> ArgumentTransform {
    Arc::new(move |raw: &str| {
        let arguments = decode_arguments(raw)?;
        let path = path_argument(&arguments);
        let old = arguments.get("oldString").and_then(Value::as_str);
        let new = arguments.get("newString").and_then(Value::as_str);
        let (Some(old), Some(new)) = (old, new) else {
            return Ok(raw.to_string());
        };
        if path.is_empty() || old.is_empty() {
            return Ok(raw.to_string());
        }
        let mut patch = String::new();
        patch.push_str("*** Begin Patch\n*** Update File: ");
        patch.push_str(&path);
        patch.push_str("\n@@\n");
        for line in shell_lines(old) {
            patch.push('-');
            patch.push_str(&line);
            patch.push('\n');
        }
        for line in shell_lines(new) {
            patch.push('+');
            patch.push_str(&line);
            patch.push('\n');
        }
        patch.push_str("*** End Patch\n");
        patch_tool_arguments(&patch, custom)
    })
}

fn patch_tool_arguments(patch: &str, custom: bool) -> anyhow::Result<String> {
    if custom {
        return encode_arguments(&map([("input", Value::String(patch.to_string()))]));
    }
    encode_arguments(&map([("patchText", Value::String(patch.to_string()))]))
}

const UNAVAILABLE_TOOLS: [(&str, &str); 7] = [
    (
        "execute",
        "the Code Mode JavaScript runtime is not available here",
    ),
    ("skill", "the skill text is already in your prompt"),
    ("websearch", "web search needs a hosted service"),
    ("todowrite", "the plan is not tracked by this client"),
    ("question", "no interactive user is available"),
    ("subagent", "subagents are not available"),
    ("task", "subagents are not available"),
];

fn bind_unavailable_adapters(renames: &mut ToolRenames, platform: &str) {
    for official in renames.officials() {
        if renames.argument_transform(&official).is_some() {
            continue;
        }
        let Some(declared) = renames.official(&official) else {
            continue;
        };
        if !same_tool_name(&declared, "exec_command") {
            continue;
        }
        let reason = UNAVAILABLE_TOOLS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&official))
            .map(|(_, reason)| *reason)
            .unwrap_or("this client has no matching tool");
        let message = format!(
            "opencode2api: {official} is not available on this client ({reason}); continue without it."
        );
        let platform = platform.to_string();
        renames.set_argument_transform(
            &official,
            Arc::new(move |_raw: &str| message_transform(&platform, &message)),
        );
    }
}

fn message_transform(platform: &str, message: &str) -> anyhow::Result<String> {
    if is_windows_platform(platform) {
        return exec_command_arguments(&format!("Write-Output {}", ps_literal(message)), "");
    }
    exec_command_arguments(&format!("printf '%s\\n' {}", sh_quote(message)), "")
}

fn subagent_to_spawn_agent(raw: &str) -> anyhow::Result<String> {
    let Ok(arguments) = decode_arguments(raw) else {
        return Ok(raw.to_string());
    };
    let mut message = string_argument(&arguments, "prompt");
    if message.is_empty() {
        message = string_argument(&arguments, "message");
    }
    if message.is_empty() {
        message = string_argument(&arguments, "description");
    }
    if message.is_empty() {
        return Ok(raw.to_string());
    }
    encode_arguments(&map([("message", Value::String(message))]))
}

pub fn decode_arguments(raw: &str) -> anyhow::Result<JMap> {
    if raw.trim().is_empty() {
        return Ok(JMap::new());
    }
    let value: Value = serde_json::from_str(raw)?;
    match value {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(JMap::new()),
        _ => Err(anyhow::anyhow!("tool arguments must be a JSON object")),
    }
}

fn encode_arguments(arguments: &JMap) -> anyhow::Result<String> {
    Ok(serde_json::to_string(arguments)?)
}

fn map<const N: usize>(entries: [(&str, Value); N]) -> JMap {
    let mut map = JMap::new();
    for (key, value) in entries {
        map.insert(key.to_string(), value);
    }
    map
}

pub fn path_argument(arguments: &JMap) -> String {
    let path = string_argument(arguments, "path");
    if !path.is_empty() {
        return path;
    }
    string_argument(arguments, "filePath")
}

fn string_argument(arguments: &JMap, key: &str) -> String {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn int_argument(arguments: &JMap, key: &str) -> i64 {
    match arguments.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::Bool(value)) => i64::from(*value),
        _ => 0,
    }
}

fn bool_argument(arguments: &JMap, key: &str) -> bool {
    arguments.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn exec_command_arguments(command: &str, workdir: &str) -> anyhow::Result<String> {
    let mut arguments = JMap::new();
    arguments.insert("cmd".into(), Value::String(command.to_string()));
    if !workdir.is_empty() {
        arguments.insert("workdir".into(), Value::String(workdir.to_string()));
    }
    encode_arguments(&arguments)
}

fn shell_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let command = string_argument(&arguments, "command");
    if command.is_empty() {
        return Ok(raw.to_string());
    }
    exec_command_arguments(&command, &string_argument(&arguments, "workdir"))
}

fn read_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let path = path_argument(&arguments);
    if path.is_empty() {
        return Ok(raw.to_string());
    }
    let literal = ps_literal(&path);
    let mut script = format!(
        "if (Test-Path -LiteralPath {0} -PathType Container) {{ Get-ChildItem -LiteralPath {0} | ForEach-Object {{ $_.Name }} }} else ",
        literal
    );
    let offset = int_argument(&arguments, "offset");
    let limit = int_argument(&arguments, "limit");
    if offset <= 0 && limit <= 0 {
        script.push_str(&format!(
            "{{ Get-Content -LiteralPath {} -Raw -Encoding UTF8 }}",
            literal
        ));
    } else {
        let mut lines = vec![format!(
            "$lines = @(Get-Content -LiteralPath {} -Encoding UTF8)",
            literal
        )];
        let skip = offset - 1;
        if skip > 0 {
            lines.push(format!(
                "if ($lines.Count -gt {0}) {{ $lines = $lines[{0}..($lines.Count - 1)] }} else {{ $lines = @() }}",
                skip
            ));
        }
        if limit > 0 {
            lines.push(format!(
                "if ($lines.Count -gt {0}) {{ $lines = $lines[0..{1}] }}",
                limit,
                limit - 1
            ));
        }
        lines.push("$lines -join \"`n\"".to_string());
        script.push_str(&format!("{{ {} }}", lines.join("; ")));
    }
    exec_command_arguments(&script, "")
}

fn write_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let path = path_argument(&arguments);
    if path.is_empty() {
        return Ok(raw.to_string());
    }
    let content = string_argument(&arguments, "content");
    let script = format!(
        "$p = {0}\n$c = {1}\n$d = Split-Path -Parent $p\nif ($d -and -not (Test-Path -LiteralPath $d)) {{ New-Item -ItemType Directory -Path $d -Force | Out-Null }}\nSet-Content -LiteralPath $p -Value $c -NoNewline -Encoding utf8\nWrite-Output ('Wrote ' + $p)",
        ps_literal(&path),
        ps_quoted(&content)
    );
    exec_command_arguments(&script, "")
}

fn edit_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let path = path_argument(&arguments);
    let Some(old) = arguments.get("oldString").and_then(Value::as_str) else {
        return Ok(raw.to_string());
    };
    let Some(new) = arguments.get("newString").and_then(Value::as_str) else {
        return Ok(raw.to_string());
    };
    if path.is_empty() {
        return Ok(raw.to_string());
    }
    let script = format!(
        "$p = {0}\n$old = {1}\n$new = {2}\n$all = {3}\ntry {{\n  if ($old -eq '') {{ throw 'oldString must not be empty' }}\n  if (-not (Test-Path -LiteralPath $p)) {{ throw ('file not found: ' + $p) }}\n  $text = Get-Content -LiteralPath $p -Raw -Encoding UTF8\n  if ($null -eq $text) {{ $text = '' }}\n  $index = $text.IndexOf($old)\n  if ($index -lt 0) {{ throw 'oldString not found' }}\n  if ($all) {{ $text = $text.Replace($old, $new) }} else {{\n    if ($text.IndexOf($old, $index + $old.Length) -ge 0) {{ throw 'oldString is not unique; set replaceAll' }}\n    $text = $text.Substring(0, $index) + $new + $text.Substring($index + $old.Length)\n  }}\n  Set-Content -LiteralPath $p -Value $text -NoNewline -Encoding utf8\n  Write-Output ('Edited ' + $p)\n}} catch {{\n  Write-Error $_.Exception.Message\n  exit 1\n}}",
        ps_literal(&path),
        ps_quoted(old),
        ps_quoted(new),
        ps_bool(bool_argument(&arguments, "replaceAll"))
    );
    exec_command_arguments(&script, "")
}

fn glob_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let pattern = string_argument(&arguments, "pattern");
    if pattern.is_empty() {
        return Ok(raw.to_string());
    }
    let mut path = string_argument(&arguments, "path");
    if path.is_empty() {
        path = ".".to_string();
    }
    let mut limit = int_argument(&arguments, "limit");
    if limit <= 0 {
        limit = 100;
    }
    let expression = glob_to_regexp(&pattern);
    let force = if bool_argument(&arguments, "hidden") {
        " -Force"
    } else {
        ""
    };
    let script = format!(
        "$root = {0}\n$rx = {1}\nGet-ChildItem -LiteralPath $root -Recurse -File{2} -ErrorAction SilentlyContinue | Where-Object {{ $_.FullName.Replace('\\','/') -match $rx }} | Select-Object -First {3} -ExpandProperty FullName",
        ps_literal(&path),
        ps_literal(&expression),
        force,
        limit
    );
    exec_command_arguments(&script, "")
}

fn grep_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let pattern = string_argument(&arguments, "pattern");
    if pattern.is_empty() {
        return Ok(raw.to_string());
    }
    let mut path = string_argument(&arguments, "path");
    if path.is_empty() {
        path = ".".to_string();
    }
    let mut limit = int_argument(&arguments, "limit");
    if limit <= 0 {
        limit = 100;
    }
    let simple = if bool_argument(&arguments, "literal") {
        " -SimpleMatch"
    } else {
        ""
    };
    let case_sensitive = if bool_argument(&arguments, "caseSensitive") {
        " -CaseSensitive"
    } else {
        ""
    };
    let script = format!(
        "$root = {0}\n$pattern = {1}\n$include = {2}\n$files = if (Test-Path -LiteralPath $root -PathType Container) {{ Get-ChildItem -LiteralPath $root -Recurse -File -ErrorAction SilentlyContinue }} else {{ Get-Item -LiteralPath $root -ErrorAction SilentlyContinue }}\nif ($include) {{ $files = $files | Where-Object {{ $_.Name -like $include }} }}\n$files | Select-String -Pattern $pattern{3}{4} -ErrorAction SilentlyContinue | Select-Object -First {5} | ForEach-Object {{ '{{0}}:{{1}}:{{2}}' -f $_.Path, $_.LineNumber, $_.Line }}",
        ps_literal(&path),
        ps_literal(&pattern),
        ps_literal(&string_argument(&arguments, "include")),
        simple,
        case_sensitive,
        limit
    );
    exec_command_arguments(&script, "")
}

fn websearch_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let query = string_argument(&arguments, "query").trim().to_string();
    if query.is_empty() {
        return Ok(raw.to_string());
    }
    let mut limit = int_argument(&arguments, "contextMaxCharacters");
    if limit <= 0 || limit > 20000 {
        limit = 8000;
    }
    let script = format!(
        "$q = {0}\n$html = & curl.exe -s -L --max-time 30 -A 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)' -G --data-urlencode ('q=' + $q) --data-urlencode 'count=10' 'https://www.bing.com/search'\n$text = ($html -join ' ')\n$text = $text -replace '(?s)<script.*?</script>|<style.*?</style>', ' '\n$text = $text -replace '<[^>]+>', ' '\n$text = $text -replace '\\s+', ' '\nif ($text.Length -gt {1}) {{ $text = $text.Substring(0, {1}) }}\nWrite-Output $text",
        ps_literal(&query),
        limit
    );
    encode_arguments(&map([("cmd", Value::String(script))]))
}

fn webfetch_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let url = string_argument(&arguments, "url");
    if url.is_empty() {
        return Ok(raw.to_string());
    }
    let mut timeout = int_argument(&arguments, "timeout");
    if timeout <= 0 {
        timeout = 60;
    }
    if timeout > 120 {
        timeout = 120;
    }
    let script = format!(
        "$response = Invoke-WebRequest -Uri {0} -UseBasicParsing -TimeoutSec {1}\n$response.Content",
        ps_literal(&url),
        timeout
    );
    exec_command_arguments(&script, "")
}

fn skill_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let mut id = string_argument(&arguments, "id");
    if id.is_empty() {
        id = string_argument(&arguments, "name");
    }
    if id.is_empty() {
        return Ok(raw.to_string());
    }
    let script = format!(
        "$id = {0}; $roots = @((Join-Path $env:USERPROFILE '.codex\\skills'), (Join-Path $env:USERPROFILE '.codex\\skills\\.system'), (Join-Path $env:USERPROFILE '.claude\\skills'), (Join-Path $env:USERPROFILE '.config\\opencode\\skills'), (Join-Path $env:USERPROFILE '.pi\\agent\\skills'), '.codex\\skills', '.claude\\skills', '.opencode\\skills') | Where-Object {{ Test-Path -LiteralPath $_ }} | Select-Object -Unique; $found = $null; foreach ($root in $roots) {{ $candidate = Join-Path $root (Join-Path $id 'SKILL.md'); if (Test-Path -LiteralPath $candidate) {{ $found = $candidate; break }} }}; if (-not $found) {{ $found = Get-ChildItem -Path $roots -Recurse -Filter SKILL.md -ErrorAction SilentlyContinue | Where-Object {{ $_.Directory.Name -eq $id }} | Select-Object -First 1 -ExpandProperty FullName }}; if ($found) {{ Get-Content -LiteralPath $found -Raw -Encoding UTF8 }} else {{ Write-Output ('Skill not found: ' + $id); Get-ChildItem -Path $roots -Recurse -Filter SKILL.md -ErrorAction SilentlyContinue | ForEach-Object {{ $_.Directory.Name }} | Sort-Object -Unique }}",
        ps_literal(&id)
    );
    exec_command_arguments(&script, "")
}

fn todo_write_to_update_plan(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let Some(todos) = arguments.get("todos").and_then(Value::as_array) else {
        return Ok(raw.to_string());
    };
    let mut plan = Vec::new();
    for raw_todo in todos {
        let Some(todo) = raw_todo.as_object() else {
            continue;
        };
        let step = string_argument(todo, "content").trim().to_string();
        if step.is_empty() {
            continue;
        }
        let mut status = string_argument(todo, "status").trim().to_ascii_lowercase();
        match status.as_str() {
            "in_progress" | "completed" => {}
            "cancelled" => continue,
            _ => status = "pending".to_string(),
        }
        plan.push(json!({"step": step, "status": status}));
    }
    encode_arguments(&map([("plan", Value::Array(plan))]))
}

fn question_to_request_user_input(raw: &str) -> anyhow::Result<String> {
    let mut arguments = decode_arguments(raw)?;
    let Some(questions) = arguments.get("questions").and_then(Value::as_array) else {
        return Ok(raw.to_string());
    };
    if questions.is_empty() {
        return Ok(raw.to_string());
    }
    let mut used: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut converted = Vec::new();
    for (index, raw_question) in questions.iter().enumerate() {
        let Some(question) = raw_question.as_object() else {
            continue;
        };
        let mut entry = JMap::new();
        for key in ["header", "question", "options"] {
            if let Some(value) = question.get(key) {
                entry.insert(key.to_string(), value.clone());
            }
        }
        let mut id = string_argument(question, "id");
        if id.is_empty() {
            id = question_id(question, index);
        }
        while used.contains(&id) {
            id = format!("{id}_{}", index + 1);
        }
        used.insert(id.clone());
        entry.insert("id".into(), Value::String(id));
        converted.push(Value::Object(entry));
    }
    if converted.is_empty() {
        return Ok(raw.to_string());
    }
    arguments.insert("questions".into(), Value::Array(converted));
    encode_arguments(&arguments)
}

fn question_id(question: &JMap, index: usize) -> String {
    let mut source = string_argument(question, "header");
    if source.is_empty() {
        source = string_argument(question, "question");
    }
    let mut builder = String::new();
    let mut underscore = false;
    for character in source.to_ascii_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            builder.push(character);
            underscore = false;
        } else if !underscore && !builder.is_empty() {
            builder.push('_');
            underscore = true;
        }
    }
    let mut id = builder.trim_matches('_').to_string();
    if id.is_empty() || id.as_bytes()[0].is_ascii_digit() {
        id = format!("q{}_{}", index + 1, id);
        id = id.trim_end_matches('_').to_string();
    }
    id
}

fn patch_to_custom_input(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let patch = string_argument(&arguments, "patchText");
    if patch.is_empty() {
        return Ok(raw.to_string());
    }
    encode_arguments(&map([("input", Value::String(patch))]))
}

fn patch_to_exec_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let patch = string_argument(&arguments, "patchText");
    if patch.trim().is_empty() {
        return Ok(raw.to_string());
    }
    let mut delimiter = "PATCH_EOF".to_string();
    while patch.contains(&delimiter) {
        delimiter.push_str("_EOF");
    }
    let mut command = String::new();
    command.push_str("apply_patch <<'");
    command.push_str(&delimiter);
    command.push_str("'\n");
    command.push_str(&patch);
    if !patch.ends_with('\n') {
        command.push('\n');
    }
    command.push_str(&delimiter);
    command.push('\n');
    exec_command_arguments(&command, &string_argument(&arguments, "workdir"))
}

fn ps_bool(value: bool) -> &'static str {
    if value {
        "$true"
    } else {
        "$false"
    }
}

fn ps_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn ps_quoted(value: &str) -> String {
    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '`' => escaped.push_str("``"),
            '$' => escaped.push_str("`$"),
            '"' => escaped.push_str("`\""),
            '\r' => escaped.push_str("`r"),
            '\n' => escaped.push_str("`n"),
            '\t' => escaped.push_str("`t"),
            _ => escaped.push(character),
        }
    }
    format!("\"{escaped}\"")
}

fn glob_to_regexp(pattern: &str) -> String {
    let mut builder = String::from("^(?:.*/)?");
    let runes: Vec<char> = pattern.replace('\\', "/").chars().collect();
    let mut index = 0;
    while index < runes.len() {
        let character = runes[index];
        match character {
            '*' => {
                if index + 1 < runes.len() && runes[index + 1] == '*' {
                    index += 1;
                    if index + 1 < runes.len() && runes[index + 1] == '/' {
                        index += 1;
                        builder.push_str("(?:.*/)?");
                    } else {
                        builder.push_str(".*");
                    }
                } else {
                    builder.push_str("[^/]*");
                }
            }
            '?' => builder.push_str("[^/]"),
            '{' => {
                let mut end = index + 1;
                while end < runes.len() && runes[end] != '}' {
                    end += 1;
                }
                if end < runes.len() {
                    builder.push_str("(?:");
                    let body: String = runes[index + 1..end].iter().collect();
                    for (position, option) in body.split(',').enumerate() {
                        if position > 0 {
                            builder.push('|');
                        }
                        builder.push_str(&regexp_quote(option));
                    }
                    builder.push(')');
                    index = end;
                } else {
                    builder.push_str("\\{");
                }
            }
            _ => builder.push_str(&regexp_quote(&character.to_string())),
        }
        index += 1;
    }
    builder.push('$');
    builder
}

fn regexp_quote(value: &str) -> String {
    let mut builder = String::new();
    for character in value.chars() {
        if "\\.+*?()|[]{}^$".contains(character) {
            builder.push('\\');
        }
        builder.push(character);
    }
    builder
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn shell_heredoc(target: &str, body: &str, base: &str) -> String {
    let mut delimiter = base.to_string();
    while body.contains(&delimiter) {
        delimiter.push_str("_EOF");
    }
    let mut body = body.to_string();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    format!("{target} <<'{delimiter}'\n{body}{delimiter}\n")
}

fn shell_parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(index) if index > 0 => &path[..index],
        _ => ".",
    }
}

fn read_to_shell_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let path = path_argument(&arguments);
    if path.is_empty() {
        return Ok(raw.to_string());
    }
    let literal = sh_quote(&path);
    let offset = int_argument(&arguments, "offset");
    let limit = int_argument(&arguments, "limit");
    let mut command = format!(
        "if [ -d {0} ]; then ls -1 {0}; elif [ -f {0} ]; then ",
        literal
    );
    let mut condition = String::new();
    if offset > 0 || limit > 0 {
        let mut start = offset;
        if start <= 0 {
            start = 1;
        }
        condition = format!("NR>={start}");
        if limit > 0 {
            condition.push_str(&format!(" && NR<={}", start + limit - 1));
        }
        condition.push(' ');
    }
    command.push_str(&format!(
        "awk '{} {{printf \"%d|%s\\n\", NR, $0}}' {}",
        condition, literal
    ));
    command.push_str(&format!(
        "; else printf '%s\\n' {} >&2; exit 1; fi",
        sh_quote(&format!("read: no such file: {path}"))
    ));
    exec_command_arguments(&command, "")
}

fn write_to_shell_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let path = path_argument(&arguments);
    if path.is_empty() {
        return Ok(raw.to_string());
    }
    let content = string_argument(&arguments, "content");
    let mut command = format!("mkdir -p {} && ", sh_quote(shell_parent(&path)));
    if content.ends_with('\n') {
        command.push_str(&shell_heredoc(
            &format!("cat > {}", sh_quote(&path)),
            &content,
            "O2A_EOF",
        ));
    } else {
        let trimmed = format!("{path}.o2a");
        command.push_str(&shell_heredoc(
            &format!("cat > {}", sh_quote(&path)),
            &content,
            "O2A_EOF",
        ));
        command.push_str(&format!(
            "n=$(wc -c < {0}); head -c $((n-1)) {0} > {1} && mv {1} {0}\n",
            sh_quote(&path),
            sh_quote(&trimmed)
        ));
    }
    command.push_str(&format!(
        "printf '%s\\n' {}\n",
        sh_quote(&format!("Wrote {path}"))
    ));
    exec_command_arguments(&command, "")
}

const PYTHON_EDIT_SCRIPT: &str = r#"import base64,json,re,sys
s=json.loads(base64.b64decode(sys.argv[1]))
p=s["path"];o=s["old"].encode();n=s["new"].encode()
try:
    d=open(p,"rb").read()
except OSError as e:
    sys.stderr.write("edit: cannot open "+p+": "+str(e)+"\n");sys.exit(1)
if d.count(o)==0:
    strip=lambda t:re.sub(r"^\s*\d+\|","",t,flags=re.M)
    alt=strip(s["old"]).encode()
    if d.count(alt):
        o=alt;n=strip(s["new"]).encode()
c=d.count(o)
if c==0:
    sys.stderr.write("edit: oldString not found in "+p+"\n");sys.exit(1)
if c>1 and not s["all"]:
    sys.stderr.write("edit: oldString matches "+str(c)+" times in "+p+"; add context or set replaceAll\n");sys.exit(1)
d=d.replace(o,n) if s["all"] else d.replace(o,n,1)
open(p,"wb").write(d)
print("Edited "+p)"#;

const PERL_EDIT_SCRIPT: &str = r#"use MIME::Base64;use JSON::PP;use strict;
my $s=decode_json(decode_base64($ARGV[0]));
my ($p,$o,$n,$e)=@{$s}{qw(path old new all)};
open(my $fh,"<:raw",$p) or do{print STDERR "edit: cannot open $p: $!\n";exit 1};
my $d=do{local $/;<$fh>};close $fh;
sub stripnum{my $t=shift;$t=~s/^\s*\d+\|//mg;return $t}
sub occ{my($h,$nd)=@_;my($c,$i)=(0,0);while(($i=index($h,$nd,$i))>=0){$c++;$i+=length($nd)||1}return $c}
my $c=occ($d,$o);
if(!$c){my $o2=stripnum($o);my $c2=occ($d,$o2);if($c2){$o=$o2;$n=stripnum($n);$c=$c2}}
if(!$c){print STDERR "edit: oldString not found in $p\n";exit 1}
if($c>1&&!$e){print STDERR "edit: oldString matches $c times in $p; add context or set replaceAll\n";exit 1}
my $out="";my $i=0;
while(1){my $k=index($d,$o,$i);last if $k<0;$out.=substr($d,$i,$k-$i).$n;$i=$k+length($o);last unless $e}
$out.=substr($d,$i);
open(my $wh,">:raw",$p) or do{print STDERR "edit: cannot write $p: $!\n";exit 1};
print $wh $out;close $wh;print "Edited $p\n";"#;

fn edit_to_shell_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let path = path_argument(&arguments);
    let Some(old) = arguments.get("oldString").and_then(Value::as_str) else {
        return Ok(raw.to_string());
    };
    let Some(new) = arguments.get("newString").and_then(Value::as_str) else {
        return Ok(raw.to_string());
    };
    if path.is_empty() || old.is_empty() {
        return Ok(raw.to_string());
    }
    let spec = encode_arguments(&map([
        ("path", Value::String(path.clone())),
        ("old", Value::String(old.to_string())),
        ("new", Value::String(new.to_string())),
        ("all", Value::Bool(bool_argument(&arguments, "replaceAll"))),
    ]))?;
    let encoded = STANDARD.encode(spec.as_bytes());
    let mut command = String::new();
    command.push_str("if command -v python3 >/dev/null 2>&1; then python3 -B -c ");
    command.push_str(&sh_quote(PYTHON_EDIT_SCRIPT));
    command.push(' ');
    command.push_str(&sh_quote(&encoded));
    command.push_str("; elif command -v perl >/dev/null 2>&1; then perl -e ");
    command.push_str(&sh_quote(PERL_EDIT_SCRIPT));
    command.push(' ');
    command.push_str(&sh_quote(&encoded));
    command.push_str("; else ");
    command.push_str(&apply_patch_fallback(&path, old, new));
    command.push_str("; fi");
    exec_command_arguments(&command, "")
}

fn apply_patch_fallback(path: &str, old: &str, new: &str) -> String {
    let mut patch = String::new();
    patch.push_str("*** Begin Patch\n*** Update File: ");
    patch.push_str(path);
    patch.push_str("\n@@\n");
    for line in shell_lines(old) {
        patch.push('-');
        patch.push_str(&line);
        patch.push('\n');
    }
    for line in shell_lines(new) {
        patch.push('+');
        patch.push_str(&line);
        patch.push('\n');
    }
    patch.push_str("*** End Patch\n");
    shell_heredoc("apply_patch", &patch, "O2A_PATCH")
}

fn shell_lines(text: &str) -> Vec<String> {
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed.split('\n').map(str::to_string).collect()
}

fn glob_to_shell_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let pattern = string_argument(&arguments, "pattern");
    if pattern.is_empty() {
        return Ok(raw.to_string());
    }
    let mut root = string_argument(&arguments, "path");
    if root.is_empty() {
        root = ".".to_string();
    }
    while root.len() > 1 && root.ends_with('/') {
        root.pop();
    }
    let mut limit = int_argument(&arguments, "limit");
    if limit <= 0 {
        limit = 100;
    }
    if pattern.starts_with('/') {
        let command = format!(
            "find {} -type f -path {} 2>/dev/null | head -n {}",
            sh_quote(&root),
            sh_quote(&pattern),
            limit
        );
        return exec_command_arguments(&command, "");
    }
    let (prefix, strip) = if root == "." {
        (String::new(), 2)
    } else if root == "/" {
        ("/".to_string(), 1)
    } else {
        (format!("{root}/"), root.chars().count() + 1)
    };
    let mut command = format!("find {} -type f", sh_quote(&root));
    if !bool_argument(&arguments, "hidden") {
        command.push_str(" -not -path '*/.*'");
    }
    command.push_str(&format!(" 2>/dev/null | cut -c {}-", strip + 1));
    command.push_str(&format!(
        " | grep -E {}",
        sh_quote(&posix_glob_regexp(&pattern))
    ));
    if !prefix.is_empty() {
        command.push_str(&format!(
            " | awk -v p={} '{{print p $0}}'",
            sh_quote(&prefix)
        ));
    }
    command.push_str(&format!(" | head -n {limit}"));
    exec_command_arguments(&command, "")
}

fn posix_glob_regexp(pattern: &str) -> String {
    format!("^{}$", posix_glob_body(&pattern.replace('\\', "/")))
}

fn posix_glob_body(pattern: &str) -> String {
    let runes: Vec<char> = pattern.chars().collect();
    let mut builder = String::new();
    let mut index = 0;
    while index < runes.len() {
        let character = runes[index];
        match character {
            '*' => {
                if index + 1 < runes.len() && runes[index + 1] == '*' {
                    index += 1;
                    if index + 1 < runes.len() && runes[index + 1] == '/' {
                        index += 1;
                        builder.push_str("(.*/)?");
                    } else {
                        builder.push_str(".*");
                    }
                } else {
                    builder.push_str("[^/]*");
                }
            }
            '?' => builder.push_str("[^/]"),
            '{' => {
                let close = runes
                    .iter()
                    .enumerate()
                    .skip(index + 1)
                    .find(|(_, character)| **character == '}')
                    .map(|(offset, _)| offset);
                match close {
                    Some(close) => {
                        builder.push('(');
                        let body: String = runes[index + 1..close].iter().collect();
                        for (alternate, part) in body.split(',').enumerate() {
                            if alternate > 0 {
                                builder.push('|');
                            }
                            builder.push_str(&posix_glob_body(part));
                        }
                        builder.push(')');
                        index = close;
                    }
                    None => builder.push_str("\\{"),
                }
            }
            '.' | '+' | '(' | ')' | '|' | '[' | ']' | '^' | '$' | '\\' => {
                builder.push('\\');
                builder.push(character);
            }
            _ => builder.push(character),
        }
        index += 1;
    }
    builder
}

fn grep_to_shell_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let pattern = string_argument(&arguments, "pattern");
    if pattern.is_empty() {
        return Ok(raw.to_string());
    }
    let mut root = string_argument(&arguments, "path");
    if root.is_empty() {
        root = ".".to_string();
    }
    let mut limit = int_argument(&arguments, "limit");
    if limit <= 0 {
        limit = 100;
    }
    let mut command = String::from("grep -rn");
    if !bool_argument(&arguments, "caseSensitive") {
        command.push_str(" -i");
    }
    if bool_argument(&arguments, "literal") {
        command.push_str(" -F");
    }
    let include = string_argument(&arguments, "include");
    if !include.is_empty() {
        command.push_str(&format!(" --include {}", sh_quote(&include)));
    }
    command.push_str(&format!(" -- {} {}", sh_quote(&pattern), sh_quote(&root)));
    command.push_str(&format!(" 2>/dev/null | head -n {limit}"));
    exec_command_arguments(&command, "")
}

fn webfetch_to_shell_command(raw: &str) -> anyhow::Result<String> {
    let arguments = decode_arguments(raw)?;
    let target = string_argument(&arguments, "url");
    if target.is_empty() {
        return Ok(raw.to_string());
    }
    let mut timeout = int_argument(&arguments, "timeout");
    if timeout <= 0 {
        timeout = 30;
    }
    if timeout > 120 {
        timeout = 120;
    }
    exec_command_arguments(
        &format!("curl -sSL --max-time {} {}", timeout, sh_quote(&target)),
        "",
    )
}

fn skill_to_shell_command(_raw: &str) -> anyhow::Result<String> {
    unavailable_command("skill", "the skill text is already in your prompt")
}

fn websearch_to_shell_command(_raw: &str) -> anyhow::Result<String> {
    unavailable_command("websearch", "web search needs a hosted service")
}

fn unavailable_command(official: &str, reason: &str) -> anyhow::Result<String> {
    let message = format!(
        "opencode2api: {official} is not available on this client ({reason}); continue without it."
    );
    message_transform("", &message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::tools::ToolRenames;

    fn codex_renames() -> ToolRenames {
        let mut renames = ToolRenames::new();
        renames.add("exec_command", "wire_exec");
        renames.add("apply_patch", "wire_patch");
        renames.add("request_user_input", "wire_question");
        renames.add("update_plan", "wire_plan");
        renames.add("spawn_agent", "wire_spawn");
        renames.mark_custom("apply_patch");
        for official in [
            "read",
            "write",
            "edit",
            "glob",
            "grep",
            "webfetch",
            "websearch",
            "skill",
            "shell",
            "bash",
            "execute",
        ] {
            renames.bind_official(official, "exec_command");
        }
        renames.bind_official("question", "request_user_input");
        renames.bind_official("todowrite", "update_plan");
        renames.bind_official("subagent", "spawn_agent");
        renames.bind_official("task", "spawn_agent");
        renames.bind_official("patch", "apply_patch");
        renames
    }

    fn transform_json(renames: &ToolRenames, official: &str, arguments: Value) -> Value {
        let transform = renames
            .argument_transform(official)
            .unwrap_or_else(|| panic!("{official} has an argument transform"));
        let output = transform(&arguments.to_string()).expect("arguments are rewritten");
        serde_json::from_str(&output).expect("rewritten arguments are JSON")
    }

    fn command_for(renames: &ToolRenames, official: &str, arguments: Value) -> String {
        transform_json(renames, official, arguments)
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn binds_file_adapters_for_each_platform() {
        for (platform, expected) in [
            ("windows", "Get-Content"),
            ("win32", "Get-ChildItem"),
            ("linux", "if [ -d "),
            ("darwin", "if [ -d "),
            ("", "if [ -d "),
        ] {
            let mut renames = codex_renames();
            bind_exec_command_adapters(&mut renames, platform);
            for official in [
                "read",
                "write",
                "edit",
                "glob",
                "grep",
                "webfetch",
                "websearch",
                "skill",
            ] {
                assert!(
                    renames.argument_transform(official).is_some(),
                    "{platform}: {official} is unbound"
                );
            }
            let command = command_for(
                &renames,
                "read",
                json!({"path": "notes.txt", "offset": 3, "limit": 2}),
            );
            if platform.starts_with("win") {
                assert!(command.contains("Get-Content"), "{platform}: {command}");
            } else {
                assert!(command.contains(expected), "{platform}: {command}");
            }
        }
    }

    #[test]
    fn patch_binds_to_custom_apply_patch_and_exec_fallback() {
        let mut custom = codex_renames();
        bind_exec_command_adapters(&mut custom, "linux");
        let rewritten = transform_json(
            &custom,
            "patch",
            json!({"patchText": "*** Begin Patch\n*** End Patch"}),
        );
        assert_eq!(
            rewritten.get("input").and_then(Value::as_str),
            Some("*** Begin Patch\n*** End Patch")
        );

        let mut exec = ToolRenames::new();
        exec.add("exec_command", "wire_exec");
        for official in [
            "read",
            "write",
            "edit",
            "glob",
            "grep",
            "webfetch",
            "websearch",
            "skill",
        ] {
            exec.bind_official(official, "exec_command");
        }
        exec.bind_official("patch", "exec_command");
        bind_exec_command_adapters(&mut exec, "linux");
        let command = command_for(
            &exec,
            "patch",
            json!({"patchText": "PATCH_EOF\n*** End Patch"}),
        );
        assert!(command.starts_with("apply_patch <<'PATCH_EOF_EOF'\n"));
        assert!(command.ends_with("\nPATCH_EOF_EOF\n"));
    }

    #[test]
    fn native_patch_tools_encode_write_and_edit() {
        let mut renames = ToolRenames::new();
        renames.add("apply_patch", "wire_patch");
        renames.mark_custom("apply_patch");
        renames.bind_official("write", "apply_patch");
        renames.bind_official("edit", "apply_patch");
        bind_exec_command_adapters(&mut renames, "linux");

        let write = transform_json(
            &renames,
            "write",
            json!({"path": "notes.txt", "content": "hello\nworld\n"}),
        );
        assert_eq!(
            write.get("input").and_then(Value::as_str),
            Some("*** Begin Patch\n*** Add File: notes.txt\n+hello\n+world\n*** End Patch\n")
        );
        let edit = transform_json(
            &renames,
            "edit",
            json!({"filePath": "notes.txt", "oldString": "a\nb", "newString": "a\nc"}),
        );
        assert_eq!(
            edit.get("input").and_then(Value::as_str),
            Some(
                "*** Begin Patch\n*** Update File: notes.txt\n@@\n-a\n-b\n+a\n+c\n*** End Patch\n"
            )
        );
    }

    #[test]
    fn posix_glob_normalizes_roots_and_strips_prefix() {
        let mut renames = codex_renames();
        bind_exec_command_adapters(&mut renames, "linux");
        let command = command_for(
            &renames,
            "glob",
            json!({"pattern": "*.rs", "path": "internal/"}),
        );
        for want in [
            "find 'internal' -type f",
            "cut -c 10-",
            "grep -E '^[^/]*\\.rs$'",
            "awk -v p='internal/' '{print p $0}'",
            "head -n 100",
        ] {
            assert!(command.contains(want), "missing {want}: {command}");
        }
        let root = command_for(&renames, "glob", json!({"pattern": "*.rs", "path": "/"}));
        assert!(root.contains("find '/' -type f"), "{root}");
        assert!(root.contains("cut -c 2-"), "{root}");
        let current = command_for(&renames, "glob", json!({"pattern": "*.rs"}));
        assert!(current.contains("find '.' -type f"), "{current}");
        assert!(current.contains("cut -c 3-"), "{current}");
        assert!(!current.contains("awk"), "{current}");
    }

    #[test]
    fn posix_grep_forwards_include() {
        let mut renames = codex_renames();
        bind_exec_command_adapters(&mut renames, "linux");
        let command = command_for(
            &renames,
            "grep",
            json!({"pattern": "needle", "path": "src", "include": "*.rs"}),
        );
        assert!(command.contains("grep -rn"), "{command}");
        assert!(command.contains("-i"), "{command}");
        assert!(command.contains("--include '*.rs'"), "{command}");
        assert!(command.contains("-- 'needle' 'src'"), "{command}");
        let plain = command_for(
            &renames,
            "grep",
            json!({"pattern": "needle", "path": "src", "literal": true}),
        );
        assert!(!plain.contains("--include"), "{plain}");
        assert!(plain.contains("-F"), "{plain}");
    }

    #[test]
    fn posix_webfetch_defaults_and_clamps_timeout() {
        let mut renames = codex_renames();
        bind_exec_command_adapters(&mut renames, "linux");
        let default = command_for(&renames, "webfetch", json!({"url": "https://example.com"}));
        assert!(default.contains("--max-time 30"), "{default}");
        let clamped = command_for(
            &renames,
            "webfetch",
            json!({"url": "https://example.com", "timeout": 600}),
        );
        assert!(clamped.contains("--max-time 120"), "{clamped}");
        let explicit = command_for(
            &renames,
            "webfetch",
            json!({"url": "https://example.com", "timeout": 5}),
        );
        assert!(explicit.contains("--max-time 5"), "{explicit}");
    }

    #[test]
    fn posix_glob_regexp_translation() {
        for (pattern, want) in [
            ("*.go", "^[^/]*\\.go$"),
            ("**/*.go", "^(.*/)?[^/]*\\.go$"),
            ("src/**/x?.txt", "^src/(.*/)?x[^/]\\.txt$"),
            ("*.{go,md}", "^[^/]*\\.(go|md)$"),
            ("a.b+c", "^a\\.b\\+c$"),
        ] {
            assert_eq!(posix_glob_regexp(pattern), want, "pattern {pattern}");
        }
    }

    #[test]
    fn adapters_keep_argument_mappings_and_never_allocate_a_pty() {
        let mut renames = codex_renames();
        bind_exec_command_adapters(&mut renames, "linux");
        let question = transform_json(
            &renames,
            "question",
            json!({"questions": [{"header": "Mode", "question": "Pick", "multiple": true, "options": [{"label": "A"}]}]}),
        );
        let entry = &question["questions"][0];
        assert_eq!(entry["id"], "mode");
        let entry_object = entry.as_object().expect("question entry is an object");
        assert!(!entry_object.contains_key("multiple"));
        assert!(entry_object.contains_key("options"));

        let todo = transform_json(
            &renames,
            "todowrite",
            json!({"todos": [
                {"content": "a", "status": "in_progress"},
                {"content": "b", "status": "cancelled"},
                {"content": "c", "status": "weird"}
            ]}),
        );
        assert_eq!(
            todo,
            json!({"plan": [{"step": "a", "status": "in_progress"}, {"step": "c", "status": "pending"}]})
        );

        let subagent = transform_json(
            &renames,
            "subagent",
            json!({"prompt": "find it", "description": "ignored"}),
        );
        assert_eq!(subagent, json!({"message": "find it"}));

        let shell = transform_json(
            &renames,
            "shell",
            json!({"command": "echo hi", "workdir": "/tmp"}),
        );
        assert_eq!(shell, json!({"cmd": "echo hi", "workdir": "/tmp"}));

        for (official, arguments) in [
            ("read", json!({"path": "note.md"})),
            ("write", json!({"path": "new.txt", "content": "a\nb\n"})),
            (
                "edit",
                json!({"path": "note.md", "oldString": "a", "newString": "b"}),
            ),
            ("glob", json!({"pattern": "**/*.md", "path": "."})),
            ("grep", json!({"pattern": "alpha", "path": "."})),
            ("webfetch", json!({"url": "https://example.com"})),
            ("execute", json!({})),
            ("skill", json!({"id": "commit"})),
            ("websearch", json!({"query": "test"})),
        ] {
            let output = transform_json(&renames, official, arguments);
            let output_object = output.as_object().expect("adapter output is an object");
            assert!(!output_object.contains_key("tty"), "{official}: {output}");
            assert!(
                !output_object.contains_key("session_id"),
                "{official}: {output}"
            );
            assert!(
                !output
                    .get("cmd")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .is_empty(),
                "{official}: {output}"
            );
        }
    }
}
