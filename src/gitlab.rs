use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use globset::Glob;
use reqwest::{Client, Method, Url};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

const MAX_RESPONSE: usize = 8 * 1024 * 1024;

pub struct GitLab {
    client: Client,
    base: Url,
    token: String,
    etags: Mutex<HashMap<String, String>>,
}

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing or invalid {key}"))
}
fn number(v: &Value, key: &str) -> Result<u64> {
    v.get(key)
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| anyhow!("missing or invalid {key}"))
}
fn segment(s: &str) -> Result<String> {
    if s.is_empty() || s.len() > 1024 || s.chars().any(|c| c.is_control()) {
        bail!("invalid path segment");
    }
    let mut url = Url::parse("https://example.invalid/")?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("invalid segment"))?
        .push(s);
    Ok(url.path().trim_start_matches('/').to_owned())
}
fn project(v: &Value) -> Result<String> {
    let repo = text(v, "repo")?;
    if repo
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
        || !repo.contains('/')
    {
        bail!("repo must be a namespace/project slug");
    }
    segment(repo)
}
fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

impl GitLab {
    pub fn from_env() -> Result<Self> {
        Self::new(
            &std::env::var("GITLAB_URL").unwrap_or_else(|_| "https://gitlab.com".into()),
            std::env::var("GITLAB_TOKEN").context("GITLAB_TOKEN is required")?,
        )
    }
    pub fn new(url: &str, token: String) -> Result<Self> {
        let mut base = Url::parse(url)?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            bail!("invalid GitLab URL");
        }
        if token.is_empty() {
            bail!("GITLAB_TOKEN is empty");
        }
        let path = format!("{}/api/v4/", base.path().trim_end_matches('/'));
        base.set_path(&path);
        Ok(Self {
            base,
            token,
            etags: Mutex::new(HashMap::new()),
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .build()?,
        })
    }
    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<(reqwest::StatusCode, reqwest::header::HeaderMap, Vec<u8>)> {
        // Every path is constructed locally; redirects are disabled to prevent token leakage.
        let url = self.base.join(path)?;
        if url.origin() != self.base.origin() || !url.path().starts_with(self.base.path()) {
            bail!("invalid API path");
        }
        let mut request = self
            .client
            .request(method, url)
            .header("PRIVATE-TOKEN", &self.token)
            .query(query);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("GitLab request failed")?;
        let status = response.status();
        let headers = response.headers().clone();
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            bail!("GitLab response too large");
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if bytes.len() + chunk.len() > MAX_RESPONSE {
                bail!("GitLab response too large");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, headers, bytes))
    }
    async fn api(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value> {
        let (status, _, bytes) = self.request(method, path, query, body).await?;
        if !status.is_success() {
            bail!("GitLab API returned HTTP {status}");
        }
        serde_json::from_slice(&bytes).context("invalid GitLab JSON")
    }
    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.api(Method::GET, path, query, None).await
    }
    pub async fn call_tool(&self, name: &str, args: Value) -> Result<Value> {
        if !args.is_object() {
            bail!("arguments must be an object");
        }
        let p = if name == "search_issues" && args.get("repo").is_none() {
            None
        } else {
            Some(project(&args)?)
        };
        let root = p.as_ref().map(|p| format!("projects/{p}"));
        let empty = [];
        match name {
            "get_issue" => {
                let path = format!("{}/issues/{}", root.unwrap(), number(&args, "number")?);
                let issue = self.get(&path, &empty).await?;
                let comments = if args["include_comments"].as_bool().unwrap_or(false) {
                    self.get(
                        &format!("{path}/notes"),
                        &[
                            ("per_page", "20".into()),
                            ("sort", "desc".into()),
                            ("order_by", "created_at".into()),
                        ],
                    )
                    .await?
                } else {
                    json!([])
                };
                Ok(
                    json!({"issue": compact_issue(&issue), "comments": comments.as_array().unwrap_or(&vec![]).iter().filter(|n| !n["system"].as_bool().unwrap_or(false)).map(|n| json!({"author":n["author"]["username"],"body":n["body"],"created_at":n["created_at"]})).collect::<Vec<_>>() }),
                )
            }
            "search_issues" => {
                let path = root.map_or_else(|| "issues".to_string(), |r| format!("{r}/issues"));
                let mut q = vec![(
                    "per_page",
                    args["limit"]
                        .as_u64()
                        .unwrap_or(30)
                        .clamp(1, 30)
                        .to_string(),
                )];
                for (from, to) in [
                    ("query", "search"),
                    ("state", "state"),
                    ("assignee", "assignee_username"),
                ] {
                    if let Some(v) = args[from].as_str() {
                        q.push((to, v.to_string()));
                    }
                }
                if let Some(labels) = args["labels"].as_array() {
                    let labels: Vec<&str> = labels
                        .iter()
                        .map(|v| v.as_str().ok_or_else(|| anyhow!("labels must be strings")))
                        .collect::<Result<_>>()?;
                    q.push(("labels", labels.join(",")));
                }
                let items = self.get(&path, &q).await?;
                Ok(json!(
                    items
                        .as_array()
                        .context("expected issue array")?
                        .iter()
                        .take(30)
                        .map(compact_issue)
                        .collect::<Vec<_>>()
                ))
            }
            "get_pr" => {
                let path = format!(
                    "{}/merge_requests/{}",
                    root.unwrap(),
                    number(&args, "number")?
                );
                let mr = self.get(&path, &empty).await?;
                let discussions = self
                    .get(
                        &format!("{path}/discussions"),
                        &[("per_page", "100".into())],
                    )
                    .await?;
                let files = if args["include_files"].as_bool().unwrap_or(false) {
                    self.get(&format!("{path}/changes"), &empty).await?["changes"]
                        .as_array()
                        .unwrap_or(&vec![])
                        .iter()
                        .map(|c| json!({"old_path":c["old_path"],"new_path":c["new_path"]}))
                        .collect::<Vec<_>>()
                } else {
                    vec![]
                };
                Ok(
                    json!({"number":mr["iid"],"title":mr["title"],"author":mr["author"]["username"],"base":mr["target_branch"],"head":mr["source_branch"],"sha":mr["sha"],"diff_refs":mr["diff_refs"],"draft":mr["draft"],"merge_status":mr["detailed_merge_status"],"state":mr["state"],"files":files,"discussions":discussions}),
                )
            }
            "get_pr_diff" => {
                let path = format!(
                    "{}/merge_requests/{}/changes",
                    root.unwrap(),
                    number(&args, "number")?
                );
                let changes = self.get(&path, &empty).await?;
                let matcher = args["path_glob"]
                    .as_str()
                    .map(|s| Glob::new(s).map(|g| g.compile_matcher()))
                    .transpose()?;
                let cap = args["max_bytes"]
                    .as_u64()
                    .unwrap_or(65536)
                    .clamp(1, 1024 * 1024) as usize;
                let mut output = String::new();
                for c in changes["changes"]
                    .as_array()
                    .context("expected changes array")?
                {
                    let path = s(c, "new_path");
                    if let Some(m) = &matcher
                        && !m.is_match(path)
                    {
                        continue;
                    }
                    let diff = s(c, "diff");
                    let lock = path
                        .rsplit('/')
                        .next()
                        .is_some_and(|p| matches!(p, "Cargo.lock" | "package-lock.json"));
                    if lock && matcher.is_none() {
                        let plus = diff
                            .lines()
                            .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                            .count();
                        let minus = diff
                            .lines()
                            .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                            .count();
                        output.push_str(&format!("[omitted lockfile {path} (+{plus}/-{minus}); pass path_glob=\"{path}\" to view]\n"));
                    } else {
                        output.push_str(&format!(
                            "diff --git a/{} b/{}\n{}",
                            s(c, "old_path"),
                            path,
                            diff
                        ));
                        output.push('\n');
                    }
                    if output.len() > cap {
                        let mut n = cap;
                        while !output.is_char_boundary(n) {
                            n -= 1;
                        }
                        output.truncate(n);
                        output.push_str("\n[truncated]\n");
                        break;
                    }
                }
                Ok(json!({"diff":output}))
            }
            "get_ci_logs" => {
                let root = root.unwrap();
                let reference = text(&args, "ref_or_run_id")?;
                let pipelines = if let Ok(id) = reference.parse::<u64>() {
                    vec![json!({"id":id})]
                } else {
                    self.get(
                        &format!("{root}/pipelines"),
                        &[("sha", reference.into()), ("per_page", "20".into())],
                    )
                    .await?
                    .as_array()
                    .context("expected pipeline array")?
                    .clone()
                };
                let mut logs = Vec::new();
                for pipeline in pipelines.iter().take(5) {
                    let id = number(pipeline, "id")?;
                    let jobs = self
                        .get(
                            &format!("{root}/pipelines/{id}/jobs"),
                            &[("per_page", "100".into())],
                        )
                        .await?;
                    for job in jobs
                        .as_array()
                        .context("expected jobs array")?
                        .iter()
                        .take(100)
                    {
                        if args["failed_only"].as_bool().unwrap_or(true)
                            && s(job, "status") != "failed"
                        {
                            continue;
                        }
                        let id = number(job, "id")?;
                        let (status, _, bytes) = self
                            .request(
                                Method::GET,
                                &format!("{root}/jobs/{id}/trace"),
                                &empty,
                                None,
                            )
                            .await?;
                        if !status.is_success() {
                            bail!("GitLab trace returned HTTP {status}");
                        }
                        logs.push(json!({"job":job["name"],"status":job["status"],"trace":clean_log(&String::from_utf8_lossy(&bytes), args["tail_lines"].as_u64().unwrap_or(250).clamp(1,2000) as usize)}));
                        if logs.len() >= 20 {
                            break;
                        }
                    }
                    if logs.len() >= 20 {
                        break;
                    }
                }
                Ok(json!({"jobs":logs}))
            }
            "post_comment" => {
                // GitLab issue and MR IIDs occupy distinct namespaces; prefer an issue if present.
                let root = root.unwrap();
                let id = number(&args, "number")?;
                let issue = format!("{root}/issues/{id}");
                let (status, _, _) = self.request(Method::GET, &issue, &empty, None).await?;
                let target = if status.is_success() {
                    issue
                } else if status == reqwest::StatusCode::NOT_FOUND {
                    format!("{root}/merge_requests/{id}")
                } else {
                    bail!("GitLab API returned HTTP {status}");
                };
                self.api(
                    Method::POST,
                    &format!("{target}/notes"),
                    &empty,
                    Some(json!({"body":text(&args,"body")?})),
                )
                .await
            }
            "create_or_update_pr" => {
                let root = root.unwrap();
                let head = text(&args, "head")?;
                let base = text(&args, "base")?;
                let path = format!("{root}/merge_requests");
                let existing = self
                    .get(
                        &path,
                        &[
                            ("state", "opened".into()),
                            ("source_branch", head.into()),
                            ("target_branch", base.into()),
                            ("per_page", "100".into()),
                        ],
                    )
                    .await?;
                let title = text(&args, "title")?;
                let title =
                    if args["draft"].as_bool().unwrap_or(false) && !title.starts_with("Draft:") {
                        format!("Draft: {title}")
                    } else {
                        title.into()
                    };
                let body = json!({"source_branch":head,"target_branch":base,"title":title,"description":text(&args,"body")?});
                if let Some(mr) = existing
                    .as_array()
                    .context("expected merge request array")?
                    .first()
                {
                    self.api(
                        Method::PUT,
                        &format!("{path}/{}", number(mr, "iid")?),
                        &empty,
                        Some(body),
                    )
                    .await
                } else {
                    self.api(Method::POST, &path, &empty, Some(body)).await
                }
            }
            "submit_pr_review" => self.review(&root.unwrap(), &args).await,
            _ => bail!("unknown tool"),
        }
    }

    async fn review(&self, root: &str, args: &Value) -> Result<Value> {
        let sha = text(args, "commit_sha")?;
        if sha.len() != 40 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
            bail!("commit_sha must be a full 40-character SHA");
        }
        let event = text(args, "event")?;
        if !matches!(event, "COMMENT" | "APPROVE" | "REQUEST_CHANGES") {
            bail!("invalid review event");
        }
        let body = args
            .get("body")
            .and_then(Value::as_str)
            .context("invalid body")?;
        let comments = match args.get("inline_comments") {
            None => &[][..],
            Some(v) => v
                .as_array()
                .context("inline_comments must be an array")?
                .as_slice(),
        };
        if comments.len() > 50 {
            bail!("at most 50 inline comments");
        }
        for c in comments {
            text(c, "path")?;
            text(c, "body")?;
            number(c, "line")?;
        }
        let path = format!("{root}/merge_requests/{}", number(args, "number")?);
        let mr = self.get(&path, &[]).await?;
        if s(&mr, "sha") != sha || s(&mr["diff_refs"], "head_sha") != sha {
            bail!("merge request head or diff version does not match commit_sha; no changes made");
        }
        let refs = &mr["diff_refs"];
        let base = text(refs, "base_sha")?;
        let start = text(refs, "start_sha")?;
        let mut positions = Vec::new();
        if !comments.is_empty() {
            let changes = self.get(&format!("{path}/changes"), &[]).await?;
            // The diff response itself must refer to the same version.
            if s(&changes, "sha") != sha
                || s(&changes["diff_refs"], "head_sha") != sha
                || s(&changes["diff_refs"], "base_sha") != base
                || s(&changes["diff_refs"], "start_sha") != start
            {
                bail!("merge request diff changed; no changes made");
            }
            let files = changes["changes"].as_array().context("missing changes")?;
            for c in comments {
                let file = files
                    .iter()
                    .find(|f| s(f, "new_path") == s(c, "path"))
                    .context("inline path not in diff")?;
                let old_line = diff_old_line(text(file, "diff")?, number(c, "line")?)
                    .context("inline line is not an added or context line in the diff")?;
                let mut position = json!({"position_type":"text","base_sha":base,"start_sha":start,"head_sha":sha,
                    "old_path":text(file,"old_path")?,"new_path":text(file,"new_path")?,"new_line":number(c,"line")?});
                if let Some(line) = old_line {
                    position["old_line"] = json!(line);
                }
                positions.push(json!({"body":text(c,"body")?,"position":position}));
            }
        }
        let mut completed = Vec::new();
        // Every step is independently committed by GitLab. Never retry an ambiguous write.
        for (index, position) in positions.into_iter().enumerate() {
            let result = self
                .api(
                    Method::POST,
                    &format!("{path}/discussions"),
                    &[],
                    Some(position),
                )
                .await;
            match result {
                Ok(v) => completed.push(json!({"step":"inline","index":index,"id":v["id"]})),
                Err(e) => bail!(
                    "review partially applied; completed={completed:?}; inline {index} failed or outcome unknown: {e}"
                ),
            }
        }
        let summary = if event == "REQUEST_CHANGES" {
            format!("**Changes requested** (reviewed commit `{sha}`)\n\n{body}")
        } else {
            body.to_owned()
        };
        if !summary.is_empty() {
            let result = self
                .api(
                    Method::POST,
                    &format!("{path}/discussions"),
                    &[],
                    Some(json!({"body":summary,"commit_id":sha})),
                )
                .await;
            match result {
                Ok(v) => completed.push(json!({"step":"body","id":v["id"]})),
                Err(e) => bail!(
                    "review partially applied; completed={completed:?}; body failed or outcome unknown: {e}"
                ),
            }
        }
        let state = if event == "APPROVE" {
            match self
                .api(
                    Method::POST,
                    &format!("{path}/approve"),
                    &[],
                    Some(json!({"sha":sha})),
                )
                .await
            {
                Ok(_) => "approved",
                Err(e) => bail!(
                    "review partially applied; completed={completed:?}; approval failed or outcome unknown: {e}"
                ),
            }
        } else if event == "REQUEST_CHANGES" {
            // GitLab's GraphQL mutation has no SHA argument. Recheck immediately before it.
            let latest = self.get(&path, &[]).await.map_err(|e| {
                anyhow!(
                    "review partially applied; completed={completed:?}; head recheck failed: {e}"
                )
            })?;
            if s(&latest, "sha") != sha {
                bail!(
                    "review partially applied; completed={completed:?}; head changed before request changes"
                );
            }
            match self
                .request_changes(text(args, "repo")?, number(args, "number")?)
                .await
            {
                Ok(true) => "changes_requested",
                Ok(false) => "changes_requested_unavailable",
                Err(e) => bail!(
                    "review partially applied; completed={completed:?}; request changes failed or outcome unknown: {e}"
                ),
            }
        } else {
            "commented"
        };
        Ok(json!({"state":state,"commit_sha":sha,"completed":completed,"atomic":false}))
    }

    async fn request_changes(&self, repo: &str, iid: u64) -> Result<bool> {
        let mut url = self.base.clone();
        let prefix = self
            .base
            .path()
            .strip_suffix("api/v4/")
            .context("invalid API base")?;
        url.set_path(&format!("{prefix}api/graphql"));
        let response = self.client.post(url).header("PRIVATE-TOKEN", &self.token)
            .json(&json!({"query":"mutation($projectPath: ID!, $iid: String!) { mergeRequestRequestChanges(input: {projectPath: $projectPath, iid: $iid}) { errors mergeRequest { id } } }","variables":{"projectPath":repo,"iid":iid.to_string()}}))
            .send().await.context("GitLab GraphQL request failed")?;
        let status = response.status();
        // Only a definitive unsupported endpoint is a fallback; transport errors are ambiguous.
        if matches!(status.as_u16(), 404 | 405 | 501) {
            return Ok(false);
        }
        if !status.is_success() {
            bail!("GitLab GraphQL returned HTTP {status}");
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            bail!("GraphQL response too large");
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if bytes.len() + chunk.len() > MAX_RESPONSE {
                bail!("GraphQL response too large");
            }
            bytes.extend_from_slice(&chunk);
        }
        let v: Value = serde_json::from_slice(&bytes)?;
        if let Some(errors) = v["errors"].as_array() {
            // A schema validation error means no mutation executed.
            if errors
                .iter()
                .all(|e| s(&e["extensions"], "code") == "undefinedField")
            {
                return Ok(false);
            }
            bail!("GitLab GraphQL rejected request");
        }
        let result = &v["data"]["mergeRequestRequestChanges"];
        if !result["errors"]
            .as_array()
            .is_some_and(|errors| errors.is_empty())
            || result["mergeRequest"]["id"].is_null()
        {
            bail!(
                "GitLab rejected request changes (reviewer assignment or permission may be required)"
            );
        }
        Ok(true)
    }
}

// None means the new line is absent; Some(None) is an addition; Some(Some(n)) is context.
fn diff_old_line(diff: &str, wanted: u64) -> Option<Option<u64>> {
    let hunk = regex::Regex::new(r"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@").ok()?;
    let (mut old, mut new, mut active) = (0, 0, false);
    for line in diff.lines() {
        if let Some(c) = hunk.captures(line) {
            old = c[1].parse().ok()?;
            new = c[2].parse().ok()?;
            active = true;
        } else if active {
            match line.as_bytes().first() {
                Some(b'+') => {
                    if new == wanted {
                        return Some(None);
                    }
                    new += 1;
                }
                Some(b'-') => old += 1,
                Some(b' ') => {
                    if new == wanted {
                        return Some(Some(old));
                    }
                    old += 1;
                    new += 1;
                }
                _ => {}
            }
        }
    }
    None
}

fn compact_issue(v: &Value) -> Value {
    json!({"number":v["iid"],"title":v["title"],"state":v["state"],"description":v["description"],"labels":v["labels"],"assignees":v["assignees"].as_array().map(|a| a.iter().map(|v| v["username"].clone()).collect::<Vec<_>>()),"updated_at":v["updated_at"]})
}
fn clean_log(input: &str, tail: usize) -> String {
    let ansi = regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap();
    let cleaned = ansi.replace_all(input, "");
    let lines: Vec<&str> = cleaned
        .lines()
        .filter(|line| !line.contains("section_start:") && !line.contains("section_end:"))
        .collect();
    let result = lines[lines.len().saturating_sub(tail)..].join("\n");
    if result.len() <= 128 * 1024 {
        result
    } else {
        let mut n = result.len() - 128 * 1024;
        while !result.is_char_boundary(n) {
            n += 1;
        }
        result[n..].to_owned()
    }
}

#[feno_plugin_sdk::async_trait]
impl feno_plugin_sdk::ToolPlugin for GitLab {
    fn tools(&self) -> Vec<Value> {
        crate::contract::tools()
    }
    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call_tool(name, arguments).await
    }
}

#[feno_plugin_sdk::async_trait]
impl feno_plugin_sdk::events::Sep3415EventSource for GitLab {
    fn descriptors(&self) -> Vec<feno_plugin_sdk::events::EventDescriptor> {
        use feno_plugin_sdk::events::{EventDescriptor, McpEventDeliveryMode};
        ["issue.updated", "merge_request.updated", "pipeline.completed"].into_iter().map(|name| EventDescriptor {
            name: name.into(),
            description: format!("GitLab {name}"),
            input_schema: json!({"type":"object","properties":{"repo":{"type":"string"},"sha":{"type":"string"},"ref":{"type":"string"},"status":{"type":"string"}},"required":["repo"]}),
            delivery: vec![McpEventDeliveryMode::Poll, McpEventDeliveryMode::Push],
        }).collect()
    }
    async fn poll_events(
        &self,
        event_name: &str,
        arguments: &Value,
        cursor: Option<&str>,
        _max_age_ms: Option<u64>,
        limit: usize,
    ) -> std::result::Result<
        feno_plugin_sdk::events::EventsPollPage,
        feno_plugin_sdk::events::Sep3415Error,
    > {
        use feno_plugin_sdk::events::{
            CursorCodec, EventOccurrence, EventsPollPage, Sep3415Error, now_ms,
        };
        use sha2::{Digest, Sha256};
        let kind = match event_name {
            "issue.updated" => "issues",
            "merge_request.updated" => "merge_requests",
            "pipeline.completed" => "pipelines",
            _ => return Err(Sep3415Error::invalid_params("unknown event")),
        };
        let p = project(arguments).map_err(|e| Sep3415Error::invalid_params(e.to_string()))?;
        let scope = format!("{}:{}", event_name, arguments);
        let key = Sha256::digest(self.token.as_bytes());
        let codec = CursorCodec::new(key)
            .map_err(|e| Sep3415Error::upstream(e.to_string()))?
            .scoped(scope.as_bytes());
        let Some(cursor) = cursor else {
            let c = codec
                .encode(now_ms(), "")
                .map_err(|e| Sep3415Error::upstream(e.to_string()))?;
            return Ok(EventsPollPage::bootstrap(c));
        };
        let watermark = codec.decode(cursor)?;
        let since = time::OffsetDateTime::from_unix_timestamp_nanos(
            i128::from(watermark.ts_ms as i64) * 1_000_000,
        )
        .map_err(|_| Sep3415Error::InvalidCursor)?
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|_| Sep3415Error::InvalidCursor)?;
        let path = format!("projects/{p}/{kind}");
        let url = self
            .base
            .join(&path)
            .map_err(|e| Sep3415Error::upstream(e.to_string()))?;
        let cache_key = format!("{scope}:{cursor}");
        let cached = self.etags.lock().unwrap().get(&cache_key).cloned();
        let mut req = self
            .client
            .get(url)
            .header("PRIVATE-TOKEN", &self.token)
            .query(&[
                ("updated_after", since.as_str()),
                ("per_page", "100"),
                ("order_by", "updated_at"),
                ("sort", "asc"),
            ]);
        if let Some(etag) = cached {
            req = req.header("If-None-Match", etag);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Sep3415Error::upstream(e.to_string()))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let retry = headers
            .get("retry-after")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(|s| s.saturating_mul(1000))
            .or_else(|| {
                headers
                    .get("x-ratelimit-reset")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|seconds| seconds.saturating_mul(1000).saturating_sub(now_ms()))
            });
        if status == reqwest::StatusCode::NOT_MODIFIED
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (status == reqwest::StatusCode::FORBIDDEN && retry.is_some())
        {
            return Ok(EventsPollPage {
                cursor: Some(cursor.into()),
                next_poll_ms: retry.or(Some(30000)),
                ..Default::default()
            });
        }
        if !status.is_success() {
            return Err(Sep3415Error::upstream(format!(
                "GitLab API returned HTTP {status}"
            )));
        }
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            return Err(Sep3415Error::upstream("response too large"));
        }
        let mut bytes = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Sep3415Error::upstream(e.to_string()))?;
            if bytes.len() + chunk.len() > MAX_RESPONSE {
                return Err(Sep3415Error::upstream("response too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let data: Value =
            serde_json::from_slice(&bytes).map_err(|e| Sep3415Error::upstream(e.to_string()))?;
        let items = data
            .as_array()
            .ok_or_else(|| Sep3415Error::upstream("expected event array"))?;
        let mut candidates = Vec::new();
        for item in items {
            if kind == "pipelines" {
                if !matches!(
                    s(item, "status"),
                    "success" | "failed" | "canceled" | "skipped" | "manual"
                ) {
                    continue;
                }
                if ["sha", "ref", "status"]
                    .iter()
                    .any(|k| arguments[*k].as_str().is_some_and(|x| s(item, k) != x))
                {
                    continue;
                }
            }
            let stamp = s(item, "updated_at");
            let Some(ts) =
                time::OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339)
                    .ok()
                    .map(|t| t.unix_timestamp_nanos().div_euclid(1_000_000) as u64)
            else {
                continue;
            };
            let id = item["id"].as_u64().unwrap_or(0).to_string();
            if (ts, id.as_str()) <= (watermark.ts_ms, watermark.last_id.as_str()) {
                continue;
            }
            candidates.push((ts, id, stamp.to_string(), item.clone()));
        }
        candidates.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let has_more = candidates.len() > limit || items.len() == 100;
        candidates.truncate(limit.max(1));
        let mut next = cursor.to_string();
        let mut events = Vec::new();
        for (ts, id, timestamp, data) in candidates {
            next = codec
                .encode(ts, &id)
                .map_err(|e| Sep3415Error::upstream(e.to_string()))?;
            events.push(EventOccurrence {
                event_id: format!("{event_name}:{id}:{ts}"),
                name: event_name.into(),
                timestamp,
                data,
                cursor: Some(next.clone()),
            });
        }
        if events.is_empty()
            && !has_more
            && let Some(etag) = headers.get("etag").and_then(|v| v.to_str().ok())
        {
            let mut cache = self.etags.lock().unwrap();
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(cache_key, etag.to_string());
        }
        Ok(EventsPollPage {
            events,
            cursor: Some(next),
            has_more,
            next_poll_ms: retry.or(Some(30000)),
            truncated: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, header, method, path},
    };

    #[test]
    fn slug_is_a_single_encoded_segment() {
        assert_eq!(
            project(&json!({"repo":"group/sub/project"})).unwrap(),
            "group%2Fsub%2Fproject"
        );
        assert!(project(&json!({"repo":"../project"})).is_err());
        assert!(project(&json!({"repo":"/project"})).is_err());
    }

    #[test]
    fn strips_ansi_sections_and_tails() {
        let input = (0..10000)
            .map(|i| format!("\x1b[31mline {i}\x1b[0m\n"))
            .collect::<String>()
            + "section_end:123:build\r\n";
        let output = clean_log(&input, 250);
        assert_eq!(output.lines().count(), 250);
        assert!(!output.contains('\x1b'));
        assert!(!output.contains("section_end"));
        assert!(output.contains("line 9999"));
    }

    #[tokio::test]
    async fn diff_omits_lockfile_unless_explicit() {
        let server = MockServer::start().await;
        let diff = format!("{}{}", "+a\n".repeat(2100), "-b\n".repeat(1900));
        Mock::given(method("GET"))
            .and(path(
                "/api/v4/projects/group%2Fproject/merge_requests/1/changes",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"changes":[
                {"old_path":"Cargo.lock","new_path":"Cargo.lock","diff":diff},
                {"old_path":"src/lib.rs","new_path":"src/lib.rs","diff":"+code\n"}
            ]})))
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let result = client
            .call_tool("get_pr_diff", json!({"repo":"group/project","number":1}))
            .await
            .unwrap();
        assert!(
            result["diff"]
                .as_str()
                .unwrap()
                .contains("[omitted lockfile Cargo.lock (+2100/-1900)")
        );
        assert!(result["diff"].as_str().unwrap().contains("+code"));
        let result = client
            .call_tool(
                "get_pr_diff",
                json!({"repo":"group/project","number":1,"path_glob":"Cargo.lock"}),
            )
            .await
            .unwrap();
        assert!(result["diff"].as_str().unwrap().contains("+a"));
    }

    #[test]
    fn schema_budget() {
        feno_plugin_sdk::testing::assert_tools_token_budget(&crate::contract::tools(), 1100);
    }

    #[tokio::test]
    async fn sdk_dispatches_tools_and_events() -> Result<()> {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v4/projects/group%2Fproject/issues/12"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "iid":12,"title":"Synthetic issue","state":"opened","labels":[]
            })))
            .expect(1)
            .mount(&upstream)
            .await;
        let plugin = GitLab::new(&upstream.uri(), "synthetic".into())?;
        let mut server = feno_plugin_sdk::testing::spawn_tools_events(plugin);
        let init = server.initialize().await?;
        assert!(init["capabilities"]["extensions"]["io.modelcontextprotocol/events"].is_object());
        server
            .send(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
            .await?;
        let listed = server
            .recv()
            .await?
            .context("missing tools/list response")?;
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 8);
        server
            .send(
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"get_issue","arguments":{"repo":"group/project","number":12}
                }}),
            )
            .await?;
        let call = server
            .recv()
            .await?
            .context("missing tools/call response")?;
        assert_ne!(call["result"]["isError"], true);
        assert!(call.to_string().contains("Synthetic issue"));
        server
            .send(
                &json!({"jsonrpc":"2.0","id":3,"method":"events/poll","params":{
                    "name":"issue.updated","arguments":{"repo":"group/project"}
                }}),
            )
            .await?;
        let poll = server
            .recv()
            .await?
            .context("missing events/poll response")?;
        assert!(poll["result"]["events"].as_array().unwrap().is_empty());
        assert!(poll["result"]["cursor"].as_str().is_some());
        server
            .send(
                &json!({"jsonrpc":"2.0","id":4,"method":"events/poll","params":{
                    "name":"issue.updated","arguments":{"repo":"group/project"},"cursor":"invalid"
                }}),
            )
            .await?;
        let invalid = server
            .recv()
            .await?
            .context("missing invalid cursor response")?;
        assert_eq!(invalid["error"]["code"], -32023);
        server.shutdown().await
    }

    #[tokio::test]
    async fn conditional_poll_preserves_cursor_and_honors_rate_limit() {
        use feno_plugin_sdk::events::Sep3415EventSource;
        let server = MockServer::start().await;
        let endpoint = "/api/v4/projects/group%2Fproject/issues";
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("if-none-match", "\"v1\""))
            .respond_with(ResponseTemplate::new(304).insert_header("retry-after", "7"))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"v1\"")
                    .set_body_json(json!([])),
            )
            .with_priority(2)
            .expect(1)
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let args = json!({"repo":"group/project"});
        let bootstrap = client
            .poll_events("issue.updated", &args, None, None, 30)
            .await
            .unwrap();
        let cursor = bootstrap.cursor.unwrap();
        assert!(bootstrap.events.is_empty());
        let first = client
            .poll_events("issue.updated", &args, Some(&cursor), None, 30)
            .await
            .unwrap();
        assert!(first.events.is_empty());
        assert_eq!(first.cursor.as_deref(), Some(cursor.as_str()));
        let next = client
            .poll_events("issue.updated", &args, Some(&cursor), None, 30)
            .await
            .unwrap();
        assert!(next.events.is_empty());
        assert_eq!(next.cursor.as_deref(), Some(cursor.as_str()));
        assert_eq!(next.next_poll_ms, Some(7000));
    }

    #[tokio::test]
    async fn poll_rate_reset_preserves_watermark() {
        use feno_plugin_sdk::events::Sep3415EventSource;
        let server = MockServer::start().await;
        let reset = (feno_plugin_sdk::events::now_ms() / 1000 + 60).to_string();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(429).insert_header("x-ratelimit-reset", reset.as_str()),
            )
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let args = json!({"repo":"group/project"});
        let cursor = client
            .poll_events("pipeline.completed", &args, None, None, 10)
            .await
            .unwrap()
            .cursor
            .unwrap();
        let page = client
            .poll_events("pipeline.completed", &args, Some(&cursor), None, 10)
            .await
            .unwrap();
        assert_eq!(page.cursor.as_deref(), Some(cursor.as_str()));
        assert!(page.events.is_empty());
        assert!((58000..=60000).contains(&page.next_poll_ms.unwrap()));
    }

    #[tokio::test]
    async fn poll_does_not_replay_delivered_occurrence() {
        use feno_plugin_sdk::events::{CursorCodec, Sep3415EventSource};
        use sha2::{Digest, Sha256};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("if-none-match", "\"unchanged\""))
            .respond_with(ResponseTemplate::new(304))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"unchanged\"")
                    .set_body_json(json!([{"id":7,"iid":3,"updated_at":"2025-01-02T00:00:00Z"}])),
            )
            .with_priority(2)
            .expect(2)
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let args = json!({"repo":"group/project"});
        let codec = CursorCodec::new(Sha256::digest(b"synthetic"))
            .unwrap()
            .scoped(format!("issue.updated:{args}"));
        let cursor = codec.encode(1_735_689_600_000, "").unwrap();
        let page = client
            .poll_events("issue.updated", &args, Some(&cursor), None, 30)
            .await
            .unwrap();
        assert_eq!(page.events.len(), 1);
        let next = page.cursor.unwrap();
        assert_ne!(next, cursor);
        let unchanged = client
            .poll_events("issue.updated", &args, Some(&next), None, 30)
            .await
            .unwrap();
        assert!(unchanged.events.is_empty());
        let not_modified = client
            .poll_events("issue.updated", &args, Some(&next), None, 30)
            .await
            .unwrap();
        assert!(not_modified.events.is_empty());
        assert_eq!(not_modified.cursor.as_deref(), Some(next.as_str()));
    }

    #[tokio::test]
    async fn poll_preserves_millisecond_watermarks_and_timezone_offsets() {
        use feno_plugin_sdk::events::{CursorCodec, Sep3415EventSource};
        use sha2::{Digest, Sha256};
        use wiremock::matchers::query_param;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("updated_after", "2025-01-01T00:00:00.123Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id":7,"updated_at":"2025-01-01T01:00:00.456789+01:00"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let args = json!({"repo":"group/project"});
        let codec = CursorCodec::new(Sha256::digest(b"synthetic"))
            .unwrap()
            .scoped(format!("issue.updated:{args}"));
        let cursor = codec.encode(1_735_689_600_123, "").unwrap();
        let page = client
            .poll_events("issue.updated", &args, Some(&cursor), None, 30)
            .await
            .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(
            codec.decode(page.cursor.as_deref().unwrap()).unwrap().ts_ms,
            1_735_689_600_456
        );
    }

    #[tokio::test]
    async fn review_pins_diff_and_approval() {
        let server = MockServer::start().await;
        let sha = "a".repeat(40);
        let refs = json!({"base_sha":"base","start_sha":"start","head_sha":sha});
        let mr = json!({"sha":sha,"diff_refs":refs});
        let changes = json!({"sha":sha,"diff_refs":refs,"changes":[{"old_path":"old.rs","new_path":"new.rs","diff":"@@ -4,2 +4,2 @@\n same\n-old\n+new\n"}]});
        let base = "/api/v4/projects/group%2Fproject/merge_requests/1";
        Mock::given(method("GET"))
            .and(path(base))
            .respond_with(ResponseTemplate::new(200).set_body_json(mr))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{base}/changes")))
            .respond_with(ResponseTemplate::new(200).set_body_json(changes))
            .mount(&server)
            .await;
        Mock::given(method("POST")).and(path(format!("{base}/discussions")))
            .and(body_json(json!({"body":"fix","position":{"position_type":"text","base_sha":"base","start_sha":"start","head_sha":sha,"old_path":"old.rs","new_path":"new.rs","new_line":5}})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id":"discussion"}))).expect(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path(format!("{base}/approve")))
            .and(body_json(json!({"sha":sha})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let result=client.call_tool("submit_pr_review",json!({"repo":"group/project","number":1,"commit_sha":sha,"event":"APPROVE","body":"","inline_comments":[{"path":"new.rs","line":5,"body":"fix"}]})).await.unwrap();
        assert_eq!(result["state"], "approved");
    }

    #[tokio::test]
    async fn review_rejects_stale_sha_before_mutation() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"sha":"other","diff_refs":{}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        assert!(client.call_tool("submit_pr_review",json!({"repo":"group/project","number":1,"commit_sha":"a".repeat(40),"event":"APPROVE","body":""})).await.is_err());
    }

    #[tokio::test]
    async fn request_changes_uses_documented_comment_fallback() {
        let server = MockServer::start().await;
        let sha = "a".repeat(40);
        let base = "/api/v4/projects/group%2Fproject/merge_requests/1";
        Mock::given(method("GET")).and(path(base)).respond_with(ResponseTemplate::new(200).set_body_json(json!({"sha":sha,"diff_refs":{"head_sha":sha,"base_sha":"base","start_sha":"start"}}))).expect(2).mount(&server).await;
        Mock::given(method("POST")).and(path(format!("{base}/discussions"))).and(body_json(json!({"body":format!("**Changes requested** (reviewed commit `{sha}`)\n\nPlease fix"),"commit_id":sha}))).respond_with(ResponseTemplate::new(201).set_body_json(json!({"id":"note"}))).expect(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/api/graphql"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let result=client.call_tool("submit_pr_review",json!({"repo":"group/project","number":1,"commit_sha":sha,"event":"REQUEST_CHANGES","body":"Please fix"})).await.unwrap();
        assert_eq!(result["state"], "changes_requested_unavailable");
        assert_eq!(result["completed"][0]["id"], "note");
    }

    #[tokio::test]
    async fn approval_failure_reports_prior_comment() {
        let server = MockServer::start().await;
        let sha = "a".repeat(40);
        let base = "/api/v4/projects/group%2Fproject/merge_requests/1";
        Mock::given(method("GET")).and(path(base)).respond_with(ResponseTemplate::new(200).set_body_json(json!({"sha":sha,"diff_refs":{"head_sha":sha,"base_sha":"base","start_sha":"start"}}))).mount(&server).await;
        Mock::given(method("POST"))
            .and(path(format!("{base}/discussions")))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id":"note123"})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("{base}/approve")))
            .respond_with(ResponseTemplate::new(409))
            .mount(&server)
            .await;
        let client = GitLab::new(&server.uri(), "synthetic".into()).unwrap();
        let error=client.call_tool("submit_pr_review",json!({"repo":"group/project","number":1,"commit_sha":sha,"event":"APPROVE","body":"looks good"})).await.unwrap_err().to_string();
        assert!(error.contains("note123") && error.contains("approval failed"));
    }
}
