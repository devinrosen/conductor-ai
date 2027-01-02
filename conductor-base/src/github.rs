use std::process::{Command, Output};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{ConductorError, Result, SubprocessFailure};
use crate::process_utils::output_within;
use crate::ticket_input::{ClosedAs, IssueDates, TicketInput, TicketLabelInput};

/// GitHub's `author_association`s that count as trusted: people with write access to the repo.
pub const TRUSTED_ASSOCIATIONS: [&str; 3] = ["OWNER", "MEMBER", "COLLABORATOR"];

/// Build an `"owner/repo"` slug from its two components.
fn repo_slug(owner: &str, repo: &str) -> String {
    format!("{owner}/{repo}")
}

/// Run `gh` with the given arguments and return the output.
/// Maps spawn failures and non-zero exit codes to `ConductorError::TicketSync`.
fn run_gh(args: &[&str]) -> Result<Output> {
    run_gh_with_token(args, None)
}

/// Build a `gh` [`Command`] with the given arguments and optional token.
///
/// When `token` is `Some`, the `GH_TOKEN` env var is set so that `gh`
/// authenticates as that identity (e.g. a GitHub App installation).
/// The caller is responsible for spawning and handling the output.
pub(crate) fn build_gh_cmd(args: &[&str], token: Option<&str>) -> Command {
    let mut cmd = Command::new("gh");
    cmd.args(args);
    if let Some(tok) = token {
        cmd.env("GH_TOKEN", tok);
    }
    cmd
}

/// Run `gh` with the given arguments and an optional explicit token.
/// When `token` is `Some`, the `GH_TOKEN` env var is set so that
/// `gh` authenticates as that identity (e.g. a GitHub App installation).
pub fn run_gh_with_token(args: &[&str], token: Option<&str>) -> Result<Output> {
    let output = build_gh_cmd(args, token)
        .output()
        .map_err(|e| ConductorError::TicketSync(format!("failed to run gh: {e}")))?;

    if !output.status.success() {
        return Err(ConductorError::TicketSync(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }

    Ok(output)
}

/// Run the GraphQL `query` with `gh api graphql` and return the response. `gh` exits 1 when any
/// part of the query fails, but still prints what it got: such a partial answer, with its `data`
/// and `errors`, is returned like a whole one (#4324). An answer without `data` is an error.
pub(crate) fn run_gh_graphql(query: &str, token: Option<&str>) -> Result<serde_json::Value> {
    let output = build_graphql_cmd(query, token)
        .output()
        .map_err(|e| ConductorError::TicketSync(format!("failed to run gh: {e}")))?;
    parse_graphql_output(output.status.success(), &output.stdout, &output.stderr)
}

/// [`run_gh_graphql`] for at most `limit`: a `gh` that still runs then is killed.
pub fn run_gh_graphql_within(
    query: &str,
    token: Option<&str>,
    limit: Duration,
) -> Result<serde_json::Value> {
    let output = output_within(&mut build_graphql_cmd(query, token), limit)
        .map_err(|e| ConductorError::TicketSync(format!("failed to run gh: {e}")))?;
    parse_graphql_output(output.status.success(), &output.stdout, &output.stderr)
}

fn build_graphql_cmd(query: &str, token: Option<&str>) -> Command {
    let field = format!("query={query}");
    build_gh_cmd(&["api", "graphql", "-f", &field], token)
}

/// The response in the output of `gh api graphql`: see [`run_gh_graphql`].
fn parse_graphql_output(success: bool, stdout: &[u8], stderr: &[u8]) -> Result<serde_json::Value> {
    let parsed = serde_json::from_slice::<serde_json::Value>(stdout);
    let parsed = match parsed {
        Ok(response) if response["data"].is_object() => return Ok(response),
        other => other,
    };
    let stderr = String::from_utf8_lossy(stderr);
    Err(ConductorError::TicketSync(match parsed {
        _ if !success && !stderr.trim().is_empty() => stderr.trim().to_string(),
        Ok(response) => match response.get("errors") {
            Some(errors) => format!("GraphQL errors: {errors}"),
            None => "the GraphQL response has no data".to_string(),
        },
        Err(e) => format!("failed to parse GraphQL output: {e}"),
    }))
}

/// Keep the error text `gh` prints before its usage dump (it prints the error, a blank
/// line, then usage). Falls back to the trimmed full stderr if nothing precedes the blank line.
fn gh_error_summary(stderr: &str) -> String {
    let trimmed = stderr.trim();
    match trimmed.split("\n\n").next().map(str::trim) {
        Some(first) if !first.is_empty() => first.to_string(),
        _ => trimmed.to_string(),
    }
}

/// A lightweight reference to a GitHub issue (title + URL).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueRef {
    pub title: String,
    pub url: String,
}

/// An open GitHub pull request returned by `gh pr list`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubPr {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub author: String,
    pub state: String,
    pub head_ref_name: String,
    pub is_draft: bool,
    pub review_decision: Option<String>,
    pub ci_status: String,
}

/// Intermediate deserialization shape for a single PR entry from `gh pr list --json`.
/// The `author` field from `gh` is a nested object; we flatten it into a plain
/// `String` when constructing [`GithubPr`].
#[derive(Deserialize)]
struct PrAuthor {
    login: String,
}

#[derive(Deserialize)]
struct RawPr {
    number: i64,
    title: String,
    #[serde(default)]
    url: String,
    author: PrAuthor,
    state: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    #[serde(rename = "isDraft", default)]
    is_draft: bool,
    #[serde(rename = "reviewDecision", default)]
    review_decision: Option<String>,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Vec<serde_json::Value>,
}

/// Parse `gh pr list --json` output into [`GithubPr`] values.
/// Returns an empty vec (with a warning) on malformed JSON.
fn parse_prs_json(json: &str) -> Vec<GithubPr> {
    let raw_prs: Vec<RawPr> = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("list_open_prs: failed to parse gh JSON: {e}");
            return vec![];
        }
    };
    raw_prs
        .into_iter()
        .map(|r| {
            let ci_status = reduce_ci_status(&r.status_check_rollup);
            GithubPr {
                number: r.number,
                title: r.title,
                url: r.url,
                author: r.author.login,
                state: r.state,
                head_ref_name: r.head_ref_name,
                is_draft: r.is_draft,
                review_decision: r.review_decision,
                ci_status,
            }
        })
        .collect()
}

/// List open pull requests for a repository identified by its remote URL.
///
/// Returns `Ok(vec![])` for non-GitHub remotes or when `gh` is unavailable /
/// not authenticated — the caller should degrade gracefully rather than error.
pub fn list_open_prs(remote_url: &str) -> Result<Vec<GithubPr>> {
    let Some((owner, repo)) = parse_github_remote(remote_url) else {
        return Ok(vec![]);
    };
    let slug = repo_slug(&owner, &repo);

    let output = match run_gh(&[
        "pr",
        "list",
        "--repo",
        &slug,
        "--state",
        "open",
        "--json",
        "number,title,url,author,state,headRefName,isDraft,reviewDecision,statusCheckRollup",
        "--limit",
        "50",
    ]) {
        Ok(o) => o,
        Err(_) => return Ok(vec![]),
    };

    let json_str = String::from_utf8_lossy(&output.stdout);
    Ok(parse_prs_json(&json_str))
}

/// A GitHub repository discovered via the `gh` CLI.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredRepo {
    pub name: String,
    /// Full "owner/repo" name
    pub full_name: String,
    pub description: String,
    /// HTTPS clone URL
    pub clone_url: String,
    /// SSH clone URL
    pub ssh_url: String,
    pub default_branch: String,
    pub private: bool,
}

/// List GitHub organizations the authenticated user belongs to via the `gh` CLI.
/// Returns org login names (e.g. `["myorg", "another-org"]`).
pub fn list_github_orgs() -> Result<Vec<String>> {
    let output = run_gh(&["api", "user/orgs", "--jq", ".[].login"])?;

    let orgs = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();

    Ok(orgs)
}

/// Discover GitHub repos for a given owner via the `gh` CLI.
/// Pass `None` for the authenticated user's personal repos, or `Some("orgname")` for an org.
/// Returns up to 200 repos.
pub fn discover_github_repos(owner: Option<&str>) -> Result<Vec<DiscoveredRepo>> {
    discover_github_repos_up_to(owner, 200)
}

/// Refuse a GitHub owner that isn't a plain account or organisation name (letters, digits,
/// `-`, `_`, `.`), so that `gh` can't read it as a flag (`--json`, `-q`).
pub fn validate_github_owner(owner: &str) -> Result<()> {
    let plain = !owner.is_empty()
        && !owner.starts_with('-')
        && owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if plain {
        Ok(())
    } else {
        Err(ConductorError::InvalidInput(format!(
            "`{owner}` isn't a GitHub account or organisation name"
        )))
    }
}

/// [`discover_github_repos`], up to `limit` repos.
pub fn discover_github_repos_up_to(
    owner: Option<&str>,
    limit: usize,
) -> Result<Vec<DiscoveredRepo>> {
    if let Some(o) = owner {
        validate_github_owner(o)?;
    }
    let limit = limit.to_string();
    let mut args = vec!["repo", "list"];
    if let Some(o) = owner {
        args.push(o);
    }
    args.extend([
        "--limit",
        &limit,
        "--json",
        "name,nameWithOwner,description,url,sshUrl,defaultBranchRef,isPrivate",
    ]);

    let output = run_gh(&args)?;

    let json_str = String::from_utf8_lossy(&output.stdout);
    let items: Vec<serde_json::Value> = serde_json::from_str(&json_str)
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh output: {e}")))?;

    let repos = items
        .into_iter()
        .map(|item| {
            let default_branch = item["defaultBranchRef"]["name"]
                .as_str()
                .unwrap_or("main")
                .to_string();
            DiscoveredRepo {
                name: item["name"].as_str().unwrap_or("").to_string(),
                full_name: item["nameWithOwner"].as_str().unwrap_or("").to_string(),
                description: item["description"].as_str().unwrap_or("").to_string(),
                clone_url: item["url"].as_str().unwrap_or("").to_string(),
                ssh_url: item["sshUrl"].as_str().unwrap_or("").to_string(),
                default_branch,
                private: item["isPrivate"].as_bool().unwrap_or(false),
            }
        })
        .collect();

    Ok(repos)
}

/// Parse a single GitHub issue JSON value into label details and assignee.
/// Shared by [`sync_github_issues`] and [`fetch_github_issue`].
fn parse_issue_metadata(issue: &serde_json::Value) -> (Vec<TicketLabelInput>, Option<String>) {
    let label_details: Vec<TicketLabelInput> = issue["labels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    l["name"].as_str().map(|name| TicketLabelInput {
                        name: name.to_string(),
                        color: l["color"].as_str().map(|c| c.to_string()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let assignee = issue["assignees"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|a| a["login"].as_str())
        .map(|s| s.to_string());
    (label_details, assignee)
}

/// Build a [`TicketInput`] from a GitHub issue JSON value.
///
/// `url` is passed explicitly because the caller chooses which field to use:
/// - `gh issue list --json` returns the HTML URL in `url`
/// - `gh api /repos/.../issues` returns the HTML URL in `html_url`
///
/// Returns an error if the issue is missing a valid `number` field, which
/// would otherwise produce a `source_id` of `"0"` and potentially collide
/// with other malformed records.
fn build_ticket_input(issue: &serde_json::Value, url: &str) -> Result<TicketInput> {
    let number = issue["number"].as_u64().ok_or_else(|| {
        ConductorError::TicketSync(format!(
            "GitHub issue is missing a valid 'number' field: {}",
            issue
        ))
    })?;
    let (label_details, assignee) = parse_issue_metadata(issue);
    let label_names: Vec<String> = label_details.iter().map(|l| l.name.clone()).collect();
    Ok(TicketInput {
        source_type: "github".to_string(),
        source_id: number.to_string(),
        title: issue["title"].as_str().unwrap_or("").to_string(),
        body: issue["body"].as_str().unwrap_or("").to_string(),
        state: "open".to_string(),
        labels: label_names,
        assignee,
        priority: None,
        url: url.to_string(),
        raw_json: serde_json::to_string(&issue).ok(),
        label_details,
        blocked_by: vec![],
        children: vec![],
        parent: None,
        github_deps: None,
        issue_dates: None,
    })
}

/// Sync open GitHub issues for a repo using the `gh` CLI.
/// Returns a list of normalized TicketInputs ready for upsert.
///
/// When `token` is `Some`, the sync runs under that identity
/// (e.g. a GitHub App installation). When `None`, falls back to the
/// default `gh` CLI user.
pub fn sync_github_issues(
    owner: &str,
    repo: &str,
    token: Option<&str>,
) -> Result<Vec<TicketInput>> {
    let repo_slug = repo_slug(owner, repo);
    let output = run_gh_with_token(
        &[
            "issue",
            "list",
            "--repo",
            &repo_slug,
            "--state",
            "open",
            "--limit",
            "200",
            "--json",
            "number,title,body,labels,assignees,state,url,milestone,createdAt",
        ],
        token,
    )?;

    let json_str = String::from_utf8_lossy(&output.stdout);
    let issues: Vec<serde_json::Value> = serde_json::from_str(&json_str)
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh output: {e}")))?;

    let mut tickets = issues
        .into_iter()
        .map(|issue| {
            // `gh issue list --json url` returns the HTML URL directly.
            let url = issue["url"].as_str().unwrap_or("").to_string();
            let mut ticket = build_ticket_input(&issue, &url)?;
            // Open now: an issue that was closed before loses its closing date and reason.
            ticket.issue_dates = Some(IssueDates {
                filed_at: issue["createdAt"].as_str().map(str::to_string),
                closed_at: None,
                closed_as: None,
            });
            Ok(ticket)
        })
        .collect::<Result<Vec<_>>>()?;

    crate::github_deps::attach_github_deps(owner, repo, &mut tickets, token);
    Ok(tickets)
}

/// The issues a page of [`read_closed_issues`] asks for.
const CLOSED_ISSUES_PAGE: u32 = 100;

/// The GraphQL query of one page of the closed issues of `owner/repo` updated since `since`
/// (RFC 3339), after the cursor `after` (`None` for the first page). GitHub's `filterBy.since`
/// filters on `updatedAt`, and closing an issue updates it, so every issue closed since `since`
/// is in the answer, with its last `closedAt`.
pub(crate) fn closed_issues_query(
    owner: &str,
    repo: &str,
    since: &str,
    after: Option<&str>,
) -> String {
    let quote = |v: &str| serde_json::to_string(v).unwrap_or_else(|_| "\"\"".to_string());
    let after = after.map_or_else(|| "null".to_string(), quote);
    format!(
        "query {{ repository(owner: {owner}, name: {repo}) {{ issues(first: {CLOSED_ISSUES_PAGE}, \
         after: {after}, states: CLOSED, filterBy: {{ since: {since} }}, \
         orderBy: {{ field: UPDATED_AT, direction: ASC }}) {{ \
         pageInfo {{ hasNextPage endCursor }} \
         nodes {{ number title body url createdAt closedAt stateReason \
         labels(first: 50) {{ nodes {{ name color }} }} \
         assignees(first: 1) {{ nodes {{ login }} }} }} }} }} }}",
        owner = quote(owner),
        repo = quote(repo),
        since = quote(since),
    )
}

/// The closed issues of a GitHub repo updated since `since`, read page by page through
/// `page(after)` until GitHub says there are no more, with no limit. `page` returns the GraphQL
/// response of the page after the cursor it is given (`None` for the first). Any page that fails
/// or doesn't hold the issues makes the whole read fail, so nothing of it is kept.
///
/// Each issue comes back closed, with its filed date, closing date and closing reason:
/// `NOT_PLANNED` and `DUPLICATE` are not planned, anything else, no reason included, is done.
pub fn read_closed_issues(
    mut page: impl FnMut(Option<&str>) -> Result<serde_json::Value>,
) -> Result<Vec<TicketInput>> {
    let mut tickets = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let response = page(after.as_deref())?;
        if let Some(errors) = response.get("errors") {
            return Err(ConductorError::TicketSync(format!(
                "reading the closed issues: GraphQL errors: {errors}"
            )));
        }
        let issues = &response["data"]["repository"]["issues"];
        let nodes = issues["nodes"].as_array().ok_or_else(|| {
            ConductorError::TicketSync(
                "reading the closed issues: the answer has no issues".to_string(),
            )
        })?;
        for node in nodes {
            tickets.push(closed_issue_input(node)?);
        }
        let info = &issues["pageInfo"];
        if !info["hasNextPage"].as_bool().unwrap_or(false) {
            return Ok(tickets);
        }
        let cursor = info["endCursor"].as_str().ok_or_else(|| {
            ConductorError::TicketSync(
                "reading the closed issues: a page says there is more, without a cursor"
                    .to_string(),
            )
        })?;
        after = Some(cursor.to_string());
    }
}

/// [`read_closed_issues`] of `owner/repo` through `gh api graphql`.
pub fn read_closed_issues_live(
    owner: &str,
    repo: &str,
    since: &str,
    token: Option<&str>,
) -> Result<Vec<TicketInput>> {
    read_closed_issues(|after| {
        run_gh_graphql(&closed_issues_query(owner, repo, since, after), token)
    })
}

/// A [`TicketInput`] of one closed issue of a [`closed_issues_query`] page. The node is put in
/// the shape of `gh issue list --json` (`labels` and `assignees` as lists) before it is read and
/// stored as the ticket's `raw_json`.
fn closed_issue_input(node: &serde_json::Value) -> Result<TicketInput> {
    let mut issue = node.clone();
    if let Some(obj) = issue.as_object_mut() {
        for key in ["labels", "assignees"] {
            let list = node[key]["nodes"].as_array().cloned().unwrap_or_default();
            obj.insert(key.to_string(), serde_json::Value::Array(list));
        }
        obj.insert("state".to_string(), serde_json::json!("CLOSED"));
    }
    let url = issue["url"].as_str().unwrap_or("").to_string();
    let mut ticket = build_ticket_input(&issue, &url)?;
    ticket.state = "closed".to_string();
    ticket.issue_dates = Some(IssueDates {
        filed_at: issue["createdAt"].as_str().map(str::to_string),
        closed_at: issue["closedAt"].as_str().map(str::to_string),
        closed_as: Some(ClosedAs::from_state_reason(issue["stateReason"].as_str())),
    });
    Ok(ticket)
}

/// Fetch open issues for a GitHub milestone via `gh api` (REST endpoint).
///
/// Returns a list of [`TicketInput`] values with `source_type = "github"` (each
/// milestone issue is a standard GitHub issue) ready for upsert into the tickets
/// table. Uses `--paginate` so milestones with more than 100 issues are fully
/// fetched; each page response is a JSON array on its own line.
///
/// When `token` is `Some`, the request runs under that identity
/// (e.g. a GitHub App installation). When `None`, falls back to the
/// default `gh` CLI user.
pub fn fetch_milestone_issues(
    owner: &str,
    repo: &str,
    milestone_number: u64,
    token: Option<&str>,
) -> Result<Vec<TicketInput>> {
    let endpoint = format!(
        "/repos/{}/{}/issues?milestone={}&state=open&per_page=100",
        owner, repo, milestone_number
    );
    let output = run_gh_with_token(&["api", "--paginate", &endpoint], token)?;

    let raw = String::from_utf8_lossy(&output.stdout);

    // `gh api --paginate` prints each page response as a separate JSON array on
    // its own line. Collect all issue objects across all pages.
    let mut all_issues: Vec<serde_json::Value> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let page: Vec<serde_json::Value> = serde_json::from_str(line).map_err(|e| {
            ConductorError::TicketSync(format!("failed to parse gh api milestone output: {e}"))
        })?;
        all_issues.extend(page);
    }

    let mut tickets = all_issues
        .into_iter()
        // The REST issues endpoint also returns pull requests; they carry a `pull_request` key.
        .filter(|issue| issue.get("pull_request").is_none())
        .map(|issue| {
            // `gh api /repos/.../issues` returns REST API JSON where `url` is
            // the API endpoint URL. Use `html_url` for the human-facing URL.
            let url = issue["html_url"].as_str().unwrap_or("").to_string();
            build_ticket_input(&issue, &url)
        })
        .collect::<Result<Vec<_>>>()?;

    crate::github_deps::attach_github_deps(owner, repo, &mut tickets, token);
    Ok(tickets)
}

/// Fetch a single GitHub issue by number and return its current state.
///
/// Unlike [`sync_github_issues`] (which hardcodes `"open"`), this function
/// reads the actual `state` field from `gh issue view` so the caller gets the
/// real open/closed status.
///
/// When `token` is `Some`, the request runs under that identity
/// (e.g. a GitHub App installation). When `None`, falls back to the
/// default `gh` CLI user.
pub fn fetch_github_issue(
    owner: &str,
    repo: &str,
    issue_number: i64,
    token: Option<&str>,
) -> Result<TicketInput> {
    let repo_slug = repo_slug(owner, repo);
    let number_str = issue_number.to_string();
    let output = run_gh_with_token(
        &[
            "issue",
            "view",
            &number_str,
            "--repo",
            &repo_slug,
            "--json",
            "number,title,body,labels,assignees,state,url,milestone",
        ],
        token,
    )?;

    let json_str = String::from_utf8_lossy(&output.stdout);
    let issue: serde_json::Value = serde_json::from_str(&json_str)
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh output: {e}")))?;

    let number = issue["number"].as_u64().ok_or_else(|| {
        ConductorError::TicketSync("gh issue view response missing 'number' field".to_string())
    })?;
    let (label_details, assignee) = parse_issue_metadata(&issue);
    let label_names: Vec<String> = label_details.iter().map(|l| l.name.clone()).collect();

    // gh issue view returns state as "OPEN" or "CLOSED"; normalize to lowercase
    let raw_state = issue["state"].as_str().unwrap_or("OPEN");
    let state = if raw_state.eq_ignore_ascii_case("open") {
        "open".to_string()
    } else {
        "closed".to_string()
    };

    let mut tickets = vec![TicketInput {
        source_type: "github".to_string(),
        source_id: number.to_string(),
        title: issue["title"].as_str().unwrap_or("").to_string(),
        body: issue["body"].as_str().unwrap_or("").to_string(),
        state,
        labels: label_names,
        assignee,
        priority: None,
        url: issue["url"].as_str().unwrap_or("").to_string(),
        raw_json: serde_json::to_string(&issue).ok(),
        label_details,
        blocked_by: vec![],
        children: vec![],
        parent: None,
        github_deps: None,
        issue_dates: None,
    }];
    crate::github_deps::attach_github_deps(owner, repo, &mut tickets, token);
    Ok(tickets.remove(0))
}

/// Trim a requested milestone title; a blank or whitespace-only title counts as absent.
pub fn normalize_milestone(milestone: Option<&str>) -> Option<&str> {
    milestone.map(str::trim).filter(|m| !m.is_empty())
}

/// Fetch a repo's open milestones as `(number, title)` pairs via `gh api`. The one place
/// that builds the milestones endpoint and parses its output.
fn fetch_open_milestones(
    owner: &str,
    repo: &str,
    token: Option<&str>,
) -> Result<Vec<(u64, String)>> {
    let endpoint = format!("repos/{owner}/{repo}/milestones?state=open&per_page=100");
    let output = run_gh_with_token(&["api", "--paginate", &endpoint], token)?;
    parse_milestones(&String::from_utf8_lossy(&output.stdout))
}

/// List the titles of a repo's open milestones via `gh api`.
pub fn list_open_milestones(owner: &str, repo: &str, token: Option<&str>) -> Result<Vec<String>> {
    Ok(fetch_open_milestones(owner, repo, token)?
        .into_iter()
        .map(|(_, t)| t)
        .collect())
}

fn check_milestone(requested: &str, open: &[String], repo_slug: &str) -> Result<()> {
    if open.iter().any(|m| m == requested) {
        return Ok(());
    }
    let listing = if open.is_empty() {
        "the repo has no open milestones".to_string()
    } else {
        format!("open milestones: {}", open.join(", "))
    };
    Err(ConductorError::TicketSync(format!(
        "milestone '{requested}' not found in {repo_slug}; {listing}"
    )))
}

/// Find the number of an open milestone by its exact (trimmed) title.
/// A miss is an error that lists the repo's open milestones.
pub fn find_milestone_number(
    owner: &str,
    repo: &str,
    title: &str,
    token: Option<&str>,
) -> Result<u64> {
    let milestones = fetch_open_milestones(owner, repo, token)?;
    let want = title.trim();
    if let Some((n, _)) = milestones.iter().find(|(_, t)| t.trim() == want) {
        return Ok(*n);
    }
    let open: Vec<String> = milestones.into_iter().map(|(_, t)| t).collect();
    check_milestone(want, &open, &repo_slug(owner, repo))?;
    Err(ConductorError::TicketSync(format!(
        "milestone '{title}' not found in {}",
        repo_slug(owner, repo)
    )))
}

/// Parse `(number, title)` pairs from `gh api --paginate` milestone output (one JSON array
/// per page, each on its own line or concatenated).
fn parse_milestones(raw: &str) -> Result<Vec<(u64, String)>> {
    let mut out = Vec::new();
    for page in serde_json::Deserializer::from_str(raw).into_iter::<Vec<serde_json::Value>>() {
        let page = page.map_err(|e| {
            ConductorError::TicketSync(format!("failed to parse gh api milestone output: {e}"))
        })?;
        for m in page {
            if let (Some(n), Some(t)) = (m["number"].as_u64(), m["title"].as_str()) {
                out.push((n, t.to_string()));
            }
        }
    }
    Ok(out)
}

/// Does a PR (a `gh pr list --json number,body,closingIssuesReferences` object) close issue
/// `issue_number`? True when `closingIssuesReferences` lists it, or the body has a closing
/// keyword (`close[sd]`, `fix[es|ed]`, `resolve[sd]`, optional colon) followed by `#N` or the
/// issue's URL, as `.github/workflows/close-linked-issues.yml` matches.
fn pr_closes_issue(pr: &serde_json::Value, issue_number: i64) -> bool {
    let linked = pr["closingIssuesReferences"]
        .as_array()
        .is_some_and(|refs| {
            refs.iter()
                .any(|r| r["number"].as_i64() == Some(issue_number))
        });
    if linked {
        return true;
    }
    let body = pr["body"].as_str().unwrap_or("").to_ascii_lowercase();
    let hash = format!("#{issue_number}");
    let url_tail = format!("/issues/{issue_number}");
    let mut words = body
        .split(|c: char| c.is_whitespace())
        .filter(|w| !w.is_empty())
        .peekable();
    while let Some(word) = words.next() {
        let kw = word.trim_end_matches(':');
        let is_keyword = matches!(
            kw,
            "close"
                | "closes"
                | "closed"
                | "fix"
                | "fixes"
                | "fixed"
                | "resolve"
                | "resolves"
                | "resolved"
        );
        if !is_keyword {
            continue;
        }
        if let Some(target) = words.peek() {
            let target = target.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            let same_number = target.ends_with(&hash);
            let same_url = target.ends_with(&url_tail);
            if same_number || same_url {
                return true;
            }
        }
    }
    false
}

/// Parse `gh pr list --json number,body,closingIssuesReferences,headRefName` output.
fn parse_merged_prs(json: &str) -> Result<Vec<serde_json::Value>> {
    serde_json::from_str(json)
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh pr list output: {e}")))
}

/// The number of the first PR in `prs` that closes issue `issue_number`.
pub fn pr_closing_issue(prs: &[serde_json::Value], issue_number: i64) -> Option<i64> {
    prs.iter()
        .find(|pr| pr_closes_issue(pr, issue_number))
        .and_then(|pr| pr["number"].as_i64())
}

/// The number of the first PR in `prs` that is PR `pr` or whose head branch is `branch`. With
/// neither given, nothing matches.
pub fn merged_pr_matching(
    prs: &[serde_json::Value],
    pr: Option<i64>,
    branch: Option<&str>,
) -> Option<i64> {
    prs.iter()
        .find(|p| {
            pr.is_some_and(|n| p["number"].as_i64() == Some(n))
                || branch.is_some_and(|b| p["headRefName"].as_str() == Some(b))
        })
        .and_then(|p| p["number"].as_i64())
}

/// How many merged PRs [`list_merged_prs`] asks for. A list this long may be cut off.
pub const MERGED_PR_LIMIT: usize = 200;

/// The most recent PRs merged into `base`, as `number`, `body`, `closingIssuesReferences` and
/// `headRefName` objects. One call answers "did a PR close issue N?" for every issue of the repo
/// and base, and "did PR N, or a PR from branch B, merge?"; match with [`pr_closing_issue`] or
/// [`merged_pr_matching`].
pub fn list_merged_prs(owner: &str, repo: &str, base: &str) -> Result<Vec<serde_json::Value>> {
    let slug = repo_slug(owner, repo);
    let output = run_gh(&[
        "pr",
        "list",
        "--repo",
        &slug,
        "--state",
        "merged",
        "--base",
        base,
        "--json",
        "number,body,closingIssuesReferences,headRefName",
        "--limit",
        &MERGED_PR_LIMIT.to_string(),
    ])?;
    parse_merged_prs(&String::from_utf8_lossy(&output.stdout))
}

/// Is the `gh issue view --json state,stateReason` output a closed-as-completed issue?
fn parse_closed_as_completed(json: &str) -> Result<bool> {
    let v: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh output: {e}")))?;
    Ok(v["state"].as_str() == Some("CLOSED") && v["stateReason"].as_str() == Some("COMPLETED"))
}

/// Is the issue closed as completed (not "not planned")?
pub fn issue_closed_as_completed(owner: &str, repo: &str, issue_number: i64) -> Result<bool> {
    let slug = repo_slug(owner, repo);
    let number = issue_number.to_string();
    let output = run_gh(&[
        "issue",
        "view",
        &number,
        "--repo",
        &slug,
        "--json",
        "state,stateReason",
    ])?;
    parse_closed_as_completed(&String::from_utf8_lossy(&output.stdout))
}

/// Is the `gh pr view --json state` output a PR closed without merging (`CLOSED`, not
/// `MERGED` or `OPEN`)?
fn parse_pr_closed_unmerged(json: &str) -> Result<bool> {
    let v: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh output: {e}")))?;
    Ok(v["state"].as_str() == Some("CLOSED"))
}

/// Was PR `pr_number` closed without merging (#3920)?
pub fn pr_closed_unmerged(owner: &str, repo: &str, pr_number: i64) -> Result<bool> {
    let slug = repo_slug(owner, repo);
    let number = pr_number.to_string();
    let output = run_gh(&["pr", "view", &number, "--repo", &slug, "--json", "state"])?;
    parse_pr_closed_unmerged(&String::from_utf8_lossy(&output.stdout))
}

/// Create a new GitHub issue via the `gh` CLI.
/// Returns `(source_id, url)` where `source_id` is the issue number as a string.
///
/// When `token` is `Some`, the issue is created under that identity
/// (e.g. a GitHub App bot). When `None`, falls back to the default `gh` CLI user.
///
/// When `milestone` is `Some` (and not blank), the title is checked against the repo's
/// open milestones first; an unknown title is an error naming the open ones, and no
/// issue is created.
///
/// `guard` checks the title and body before anything else, so text naming a private
/// registered repo never reaches a public repo (#4176).
#[allow(clippy::too_many_arguments)]
pub fn create_github_issue(
    guard: &crate::private_names::PrivateNamesGuard<'_>,
    owner: &str,
    repo: &str,
    title: &str,
    body: &str,
    labels: &[&str],
    milestone: Option<&str>,
    token: Option<&str>,
) -> Result<(String, String)> {
    guard.check(owner, repo, &[title, body])?;
    let repo_slug = repo_slug(owner, repo);
    let milestone = normalize_milestone(milestone);
    if let Some(requested) = milestone {
        let open = list_open_milestones(owner, repo, token)?;
        check_milestone(requested, &open, &repo_slug)?;
    }
    let mut args = vec![
        "issue", "create", "--repo", &repo_slug, "--title", title, "--body", body,
    ];
    for label in labels {
        args.push("--label");
        args.push(label);
    }
    if let Some(m) = milestone {
        args.push("--milestone");
        args.push(m);
    }
    let output = build_gh_cmd(&args, token).output().map_err(|e| {
        ConductorError::GhCli(SubprocessFailure::from_message(
            "gh issue create",
            format!("failed to run gh: {e}"),
        ))
    })?;
    if !output.status.success() {
        return Err(ConductorError::GhCli(SubprocessFailure {
            command: "gh issue create".to_string(),
            exit_code: output.status.code(),
            stderr: gh_error_summary(&String::from_utf8_lossy(&output.stderr)),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        }));
    }

    // `gh issue create` prints the issue URL on stdout, e.g.
    // https://github.com/owner/repo/issues/42
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();

    // Extract the issue number from the URL's last path segment.
    let number = url.rsplit('/').next().unwrap_or("").to_string();

    if number.is_empty() {
        return Err(ConductorError::GhCli(SubprocessFailure::from_message(
            "gh issue create",
            format!("unexpected output: {url}"),
        )));
    }

    Ok((number, url))
}

/// Search for existing GitHub issues matching a query, filtered by label.
///
/// When `token` is `Some`, the search runs under that identity
/// (e.g. a GitHub App bot). When `None`, falls back to the default `gh` CLI user.
pub fn list_issues_by_search(
    owner: &str,
    repo: &str,
    query: &str,
    label: &str,
    limit: u32,
    token: Option<&str>,
) -> Result<Vec<IssueRef>> {
    let repo_slug = repo_slug(owner, repo);
    let limit_str = limit.to_string();
    let output = run_gh_with_token(
        &[
            "issue",
            "list",
            "--repo",
            &repo_slug,
            "--search",
            query,
            "--label",
            label,
            "--json",
            "title,url",
            "--limit",
            &limit_str,
        ],
        token,
    )?;

    let json_str = String::from_utf8_lossy(&output.stdout);
    let issues: Vec<IssueRef> = serde_json::from_str(json_str.trim())
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh output: {e}")))?;

    Ok(issues)
}

/// The parts of a GitHub remote URL, as split by [`split_github_remote`].
struct GitHubRemote<'a> {
    /// Everything up to and including `git@github.com:` or `github.com/`.
    prefix: &'a str,
    owner: &'a str,
    repo: &'a str,
    /// `.git` when the URL ends with it, else empty.
    suffix: &'a str,
}

/// The one reading of a GitHub remote URL's form, SSH (git@github.com:owner/repo.git) or
/// HTTPS (https://github.com/owner/repo.git).
fn split_github_remote(url: &str) -> Option<GitHubRemote<'_>> {
    let parts = |marker_end: usize, path: &'_ str| {
        let (path, suffix) = match path.strip_suffix(".git") {
            Some(stripped) => (stripped, ".git"),
            None => (path, ""),
        };
        let (owner, repo) = path.split_once('/')?;
        Some((marker_end, owner.len(), repo.len(), suffix.len()))
    };
    let ssh = url
        .strip_prefix("git@github.com:")
        .and_then(|rest| parts(url.len() - rest.len(), rest));
    let (start, owner_len, repo_len, suffix_len) = ssh.or_else(|| {
        let start = url.find("github.com/")? + "github.com/".len();
        parts(start, url[start..].split("github.com/").next()?)
    })?;
    let repo_start = start + owner_len + 1;
    let repo_end = repo_start + repo_len;
    Some(GitHubRemote {
        prefix: &url[..start],
        owner: &url[start..start + owner_len],
        repo: &url[repo_start..repo_end],
        suffix: &url[repo_end..repo_end + suffix_len],
    })
}

/// Parse a GitHub remote URL to extract owner and repo name.
/// Handles both SSH (git@github.com:owner/repo.git) and HTTPS (https://github.com/owner/repo.git).
pub fn parse_github_remote(remote_url: &str) -> Option<(String, String)> {
    let remote = split_github_remote(remote_url)?;
    Some((remote.owner.to_string(), remote.repo.to_string()))
}

/// The page of pull request `number` of the repo at `remote_url`:
/// `https://github.com/<owner>/<repo>/pull/<number>`. `None` when the remote isn't on GitHub.
pub fn pr_url(remote_url: &str, number: u64) -> Option<String> {
    let (owner, repo) = parse_github_remote(remote_url)?;
    Some(format!("https://github.com/{owner}/{repo}/pull/{number}"))
}

/// The repo's current `(owner, repo)` on GitHub, from `gh api repos/<owner>/<repo>`.
/// GitHub redirects a renamed or transferred repo, so `full_name` is the new name.
pub fn fetch_repo_full_name(
    owner: &str,
    repo: &str,
    token: Option<&str>,
) -> Result<(String, String)> {
    let path = format!("repos/{owner}/{repo}");
    let output = run_gh_with_token(&["api", &path, "--jq", ".full_name"], token)?;
    let full = String::from_utf8_lossy(&output.stdout).trim().to_string();
    match full.split_once('/') {
        Some((o, r)) if !o.is_empty() && !r.is_empty() => Ok((o.to_string(), r.to_string())),
        _ => Err(ConductorError::TicketSync(format!(
            "unexpected full_name for {owner}/{repo}: {full:?}"
        ))),
    }
}

/// `url` with its `owner/repo` replaced, keeping the URL's form: the prefix up to
/// `git@github.com:` or `github.com/` (scheme, credentials, `ssh://`) and a `.git` suffix
/// only if it had one. `None` when [`parse_github_remote`] wouldn't parse `url`.
pub fn rewrite_github_remote(url: &str, new_owner: &str, new_repo: &str) -> Option<String> {
    let GitHubRemote { prefix, suffix, .. } = split_github_remote(url)?;
    Some(format!("{prefix}{new_owner}/{new_repo}{suffix}"))
}

/// Rich PR detail returned by [`get_pr_detail`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrDetail {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,     // "OPEN" | "MERGED" | "CLOSED"
    pub ci_status: String, // "passing" | "failing" | "pending" | "none" | "unknown"
}

/// Reduce a `statusCheckRollup` JSON array to a single CI status string.
fn reduce_ci_status(rollup: &[serde_json::Value]) -> String {
    if rollup.is_empty() {
        return "none".to_string();
    }
    let mut any_failure = false;
    let mut any_pending = false;
    let mut all_success = true;
    for check in rollup {
        let conclusion = check.get("conclusion").and_then(|v| v.as_str());
        match conclusion {
            Some("FAILURE") | Some("ERROR") | Some("TIMED_OUT") | Some("CANCELLED") => {
                any_failure = true;
                all_success = false;
            }
            Some("SUCCESS") => {}
            Some("NEUTRAL") | Some("SKIPPED") => {
                // neutral/skipped don't block overall success
            }
            None | Some("PENDING") | Some("") | Some("ACTION_REQUIRED") => {
                any_pending = true;
                all_success = false;
            }
            _ => {
                all_success = false;
            }
        }
    }
    if any_failure {
        "failing".to_string()
    } else if all_success {
        "passing".to_string()
    } else if any_pending {
        "pending".to_string()
    } else {
        "unknown".to_string()
    }
}

/// Intermediate deserialization shape for `get_pr_detail` response.
#[derive(Deserialize)]
struct RawPrDetail {
    number: i64,
    title: String,
    url: String,
    state: String,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Vec<serde_json::Value>,
}

/// Get rich PR detail for a branch from GitHub. Returns `None` on any error
/// (gh unavailable, non-GitHub remote, no PR found). Uses `--state all` so
/// merged/closed PRs are included.
pub fn get_pr_detail(remote_url: &str, branch: &str) -> Option<PrDetail> {
    let (owner, repo) = parse_github_remote(remote_url)?;
    let slug = repo_slug(&owner, &repo);
    let output = run_gh(&[
        "pr",
        "list",
        "--repo",
        &slug,
        "--head",
        branch,
        "--state",
        "all",
        "--json",
        "number,title,url,state,statusCheckRollup",
        "--limit",
        "1",
    ])
    .ok()?;

    let json_str = String::from_utf8_lossy(&output.stdout);
    let items: Vec<RawPrDetail> = serde_json::from_str(json_str.trim()).ok()?;
    let raw = items.into_iter().next()?;
    let ci_status = reduce_ci_status(&raw.status_check_rollup);
    Some(PrDetail {
        number: raw.number,
        title: raw.title,
        url: raw.url,
        state: raw.state,
        ci_status,
    })
}

/// Detect the PR number for a branch using `gh pr list`.
pub fn detect_pr_number(remote_url: &str, branch: &str) -> Option<i64> {
    let (owner, repo) = parse_github_remote(remote_url)?;
    let slug = repo_slug(&owner, &repo);
    let output = run_gh(&[
        "pr", "list", "--repo", &slug, "--head", branch, "--json", "number", "--limit", "1",
    ])
    .ok()?;

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).ok()?;
    json.first()?.get("number")?.as_i64()
}

/// Check whether a merged PR exists for a branch using `gh pr list --state merged`.
pub fn has_merged_pr(remote_url: &str, branch: &str) -> bool {
    let Some((owner, repo)) = parse_github_remote(remote_url) else {
        return false;
    };
    let slug = repo_slug(&owner, &repo);
    let Ok(output) = run_gh(&[
        "pr", "list", "--repo", &slug, "--head", branch, "--state", "merged", "--json", "number",
        "--limit", "1",
    ]) else {
        return false;
    };
    let Ok(json) = serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout) else {
        return false;
    };
    !json.is_empty()
}

/// A merged PR for a branch: when it merged and the head commit it merged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergedPr {
    /// `mergedAt` (ISO 8601). Empty means unknown (always eligible).
    pub merged_at: String,
    /// `headRefOid` of the PR. Empty means unknown.
    pub head_oid: String,
    /// PR number, when known.
    pub number: Option<u64>,
}

/// Given a remote URL and a list of branch names, return the subset of branches
/// that have at least one merged PR. Makes a single `gh pr list` call per repo
/// instead of one per branch, avoiding N+1 API calls.
/// Returns a map of branch name → [`MergedPr`] (newest merged PR wins) for
/// branches that have a merged PR in the repo. Branches not found in merged
/// PRs are absent from the map. Returns an empty map on any API failure.
pub fn merged_branches_for_repo(
    remote_url: &str,
    branches: &[String],
) -> std::collections::HashMap<String, MergedPr> {
    if branches.is_empty() {
        return std::collections::HashMap::new();
    }
    let Some((owner, repo)) = parse_github_remote(remote_url) else {
        return std::collections::HashMap::new();
    };
    let slug = repo_slug(&owner, &repo);
    let limit = branches.len().max(50).to_string();
    let Ok(output) = run_gh(&[
        "pr",
        "list",
        "--repo",
        &slug,
        "--state",
        "merged",
        "--json",
        "headRefName,mergedAt,headRefOid,number",
        "--limit",
        &limit,
    ]) else {
        return std::collections::HashMap::new();
    };
    let Ok(json) = std::str::from_utf8(&output.stdout) else {
        return std::collections::HashMap::new();
    };
    parse_merged_branches_json(json, branches)
}

/// The newest merged PR whose head is `branch` on the GitHub repo at `remote_url`.
/// Filters with `--head`, so an older PR can't fall off the page the way it can in
/// [`merged_branches_for_repo`]. Returns `None` when the remote isn't GitHub, `gh`
/// fails, or no merged PR exists (best-effort).
pub fn merged_pr_for_branch(remote_url: &str, branch: &str) -> Option<MergedPr> {
    let (owner, repo) = parse_github_remote(remote_url)?;
    let slug = repo_slug(&owner, &repo);
    let output = run_gh(&[
        "pr",
        "list",
        "--repo",
        &slug,
        "--head",
        branch,
        "--state",
        "merged",
        "--json",
        "headRefName,mergedAt,headRefOid,number",
        "--limit",
        "20",
    ])
    .inspect_err(|e| {
        tracing::warn!(repo = %slug, branch, "merged PR lookup failed: {e}");
    })
    .ok()?;
    let json = std::str::from_utf8(&output.stdout)
        .inspect_err(|e| {
            tracing::warn!(repo = %slug, branch, "merged PR lookup returned non-UTF-8 output: {e}");
        })
        .ok()?;
    parse_merged_branches_json(json, &[branch.to_string()]).remove(branch)
}

/// A PR of a branch, in any state, as [`prs_for_branches`] finds it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchPr {
    pub number: u64,
    pub url: String,
    pub state: BranchPrState,
    /// ISO 8601. `None` unless it merged.
    pub merged_at: Option<String>,
    /// ISO 8601. Set for a merged PR too.
    pub closed_at: Option<String>,
    pub head_ref_oid: String,
}

/// The state of a [`BranchPr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum BranchPrState {
    Open,
    /// Closed without a merge.
    Closed,
    Merged,
}

/// How many PRs of one branch [`prs_for_branches`] asks for, the newest first.
const PRS_PER_BRANCH: usize = 20;

/// The PRs whose head is one of `branches` on the GitHub repo at `remote_url`, newest first, by
/// branch. One request for all of them, however old they are, where a page of `gh pr list` would
/// miss the old ones. A branch with no PR isn't in the map.
///
/// An answer that lacks any branch is an error: it doesn't say that the branch has no PR. A remote
/// that isn't GitHub has no PRs to look up.
pub fn prs_for_branches(
    remote_url: &str,
    branches: &[String],
) -> Result<std::collections::HashMap<String, Vec<BranchPr>>> {
    let Some((owner, repo)) = parse_github_remote(remote_url) else {
        return Ok(std::collections::HashMap::new());
    };
    if branches.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let response = run_gh_graphql(&build_branch_prs_query(&owner, &repo, branches), None)?;
    parse_branch_prs(&response, branches)
}

/// One aliased `pullRequests` per branch: `b0` for the first, and so on.
fn build_branch_prs_query(owner: &str, repo: &str, branches: &[String]) -> String {
    // A JSON string is a GraphQL string.
    let quoted = |s: &str| serde_json::Value::from(s).to_string();
    let mut query = format!(
        "query {{ repository(owner: {}, name: {}) {{",
        quoted(owner),
        quoted(repo)
    );
    for (i, branch) in branches.iter().enumerate() {
        query.push_str(&format!(
            " b{i}: pullRequests(headRefName: {}, first: {PRS_PER_BRANCH}, \
             orderBy: {{field: CREATED_AT, direction: DESC}}) \
             {{ nodes {{ number url state mergedAt closedAt headRefOid }} }}",
            quoted(branch)
        ));
    }
    query.push_str(" } }");
    query
}

/// The answer to [`build_branch_prs_query`] for the same `branches`.
fn parse_branch_prs(
    response: &serde_json::Value,
    branches: &[String],
) -> Result<std::collections::HashMap<String, Vec<BranchPr>>> {
    if let Some(errors) = response.get("errors").filter(|e| !e.is_null()) {
        return Err(ConductorError::TicketSync(format!(
            "looking up the PRs of its branches: {errors}"
        )));
    }
    let mut found = std::collections::HashMap::new();
    for (i, branch) in branches.iter().enumerate() {
        let nodes = &response["data"]["repository"][format!("b{i}")]["nodes"];
        let prs = serde_json::from_value::<Vec<BranchPr>>(nodes.clone()).map_err(|e| {
            ConductorError::TicketSync(format!("reading the PRs of branch {branch}: {e}"))
        })?;
        if !prs.is_empty() {
            found.insert(branch.clone(), prs);
        }
    }
    Ok(found)
}

pub(crate) fn parse_merged_branches_json(
    json: &str,
    branches: &[String],
) -> std::collections::HashMap<String, MergedPr> {
    #[derive(serde::Deserialize)]
    struct PrHead {
        #[serde(rename = "headRefName")]
        head_ref_name: String,
        #[serde(rename = "mergedAt")]
        merged_at: String,
        #[serde(rename = "headRefOid", default)]
        head_ref_oid: String,
        #[serde(default)]
        number: Option<u64>,
    }
    let Ok(prs) = serde_json::from_str::<Vec<PrHead>>(json) else {
        return std::collections::HashMap::new();
    };
    let branch_set: std::collections::HashSet<&str> = branches.iter().map(String::as_str).collect();
    let mut result = std::collections::HashMap::new();
    // gh lists newest first; keep the first entry per branch.
    for p in prs {
        if branch_set.contains(p.head_ref_name.as_str()) {
            result.entry(p.head_ref_name).or_insert(MergedPr {
                merged_at: p.merged_at,
                head_oid: p.head_ref_oid,
                number: p.number,
            });
        }
    }
    result
}

/// Close a GitHub issue as completed via the `gh` CLI.
pub fn close_github_issue(owner: &str, repo: &str, issue_number: &str) -> Result<()> {
    close_issue_as_completed(owner, repo, issue_number, None)
}

/// One comment of an issue, as [`fetch_issue_text`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueComment {
    /// The author's login; empty when GitHub doesn't say (a deleted account).
    pub author: String,
    pub body: String,
}

/// The login `gh` is authenticated as: the author of the comments this install posts (#3872).
/// Read once per process.
pub fn current_user_login() -> Result<String> {
    static LOGIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(login) = LOGIN.get() {
        return Ok(login.clone());
    }
    let output = run_gh(&["api", "user", "--jq", ".login"])?;
    let login = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if login.is_empty() {
        return Err(ConductorError::TicketSync(
            "`gh api user` returned no login".into(),
        ));
    }
    Ok(LOGIN.get_or_init(|| login).clone())
}

/// One label of an issue, as both `gh issue view --json labels` and the REST API give it.
#[derive(Deserialize)]
struct IssueLabel {
    name: String,
}

/// The names of `labels`.
fn label_names(labels: Vec<IssueLabel>) -> Vec<String> {
    labels.into_iter().map(|l| l.name).collect()
}

/// An issue's title, body, label names and comments, oldest comment first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueText {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub comments: Vec<IssueComment>,
}

/// Read issue `issue_number`'s title, body, labels and comments with `gh issue view` (#3872).
pub fn fetch_issue_text(owner: &str, repo: &str, issue_number: &str) -> Result<IssueText> {
    let repo_slug = repo_slug(owner, repo);
    let output = run_gh(&[
        "issue",
        "view",
        issue_number,
        "--repo",
        &repo_slug,
        "--json",
        "title,body,comments,labels",
    ])?;
    parse_issue_text(&output.stdout, issue_number)
}

/// Parse the `gh issue view --json title,body,comments,labels` output of issue `issue_number`.
fn parse_issue_text(stdout: &[u8], issue_number: &str) -> Result<IssueText> {
    #[derive(Deserialize)]
    struct Author {
        #[serde(default)]
        login: String,
    }
    #[derive(Deserialize)]
    struct Comment {
        author: Option<Author>,
        #[serde(default)]
        body: String,
    }
    #[derive(Deserialize)]
    struct Issue {
        #[serde(default)]
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        comments: Vec<Comment>,
        #[serde(default)]
        labels: Vec<IssueLabel>,
    }
    let issue: Issue = serde_json::from_slice(stdout).map_err(|e| {
        ConductorError::TicketSync(format!(
            "unreadable `gh issue view {issue_number}` output: {e}"
        ))
    })?;
    Ok(IssueText {
        title: issue.title,
        body: issue.body,
        labels: label_names(issue.labels),
        comments: issue
            .comments
            .into_iter()
            .map(|c| IssueComment {
                author: c.author.map(|a| a.login).unwrap_or_default(),
                body: c.body,
            })
            .collect(),
    })
}

/// What the queue reads of an issue before it starts anything for it (#4600): its text, labels
/// and who wrote it. [`fetch_issue_text`] can't give it: `gh issue view --json` has no
/// `authorAssociation`, so this is read with the REST call, and the two share the parsing of
/// the labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueStartFacts {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    /// The author's login; `None` when GitHub doesn't say (a deleted account).
    pub author: Option<String>,
    /// GitHub's `author_association` (`OWNER`, `MEMBER`, `COLLABORATOR`, `CONTRIBUTOR`, `NONE`,
    /// ...); `None` when GitHub doesn't give one.
    pub author_association: Option<String>,
}

/// Read issue `issue_number`'s title, body, labels, author and `author_association` with one
/// `gh api repos/{owner}/{repo}/issues/{n}` call (#4600). `gh issue view --json` has no
/// `authorAssociation`, so this uses the REST call.
pub fn fetch_issue_start_facts(
    owner: &str,
    repo: &str,
    issue_number: &str,
) -> Result<IssueStartFacts> {
    let path = format!("repos/{owner}/{repo}/issues/{issue_number}");
    let output = run_gh(&["api", &path])?;
    parse_issue_start_facts(&output.stdout, issue_number)
}

/// Parse the `gh api repos/{o}/{r}/issues/{n}` output of issue `issue_number`.
fn parse_issue_start_facts(stdout: &[u8], issue_number: &str) -> Result<IssueStartFacts> {
    #[derive(Deserialize)]
    struct User {
        #[serde(default)]
        login: Option<String>,
    }
    #[derive(Deserialize)]
    struct Issue {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        labels: Vec<IssueLabel>,
        #[serde(default)]
        user: Option<User>,
        #[serde(default)]
        author_association: Option<String>,
    }
    let issue: Issue = serde_json::from_slice(stdout).map_err(|e| {
        ConductorError::TicketSync(format!(
            "unreadable `gh api` output of issue {issue_number}: {e}"
        ))
    })?;
    Ok(IssueStartFacts {
        title: issue.title.unwrap_or_default(),
        body: issue.body.unwrap_or_default(),
        labels: label_names(issue.labels),
        author: issue
            .user
            .and_then(|u| u.login)
            .filter(|login| !login.is_empty()),
        author_association: issue.author_association.filter(|a| !a.is_empty()),
    })
}

/// Post `body` as a comment on a GitHub issue with the `gh` account in use (`queue answer`,
/// #4519). The body goes on stdin (`--body-file -`), so its length and quoting don't matter.
/// Returns the comment's URL when `gh` printed one.
///
/// An error that is a [`ConductorError::TicketSync`] means nothing was posted (`gh` didn't run or
/// exited non-zero). An [`ConductorError::Io`] error means the outcome is unknown.
pub fn comment_on_issue(
    owner: &str,
    repo: &str,
    issue_number: &str,
    body: &str,
) -> Result<Option<String>> {
    use std::io::Write as _;
    use std::process::Stdio;

    let repo_slug = repo_slug(owner, repo);
    let args = [
        "issue",
        "comment",
        issue_number,
        "--repo",
        &repo_slug,
        "--body-file",
        "-",
    ];
    let mut child = build_gh_cmd(&args, None)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ConductorError::TicketSync(format!("failed to run gh: {e}")))?;
    // A failed write usually means gh exited early; its stderr says why, so read it either way.
    let write = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(body.as_bytes()));
    // Once gh has run, an error that leaves its outcome unknown is an `Io` error: the comment may
    // have been posted. Every `TicketSync` error from here on means that nothing was posted.
    let output = child.wait_with_output().map_err(ConductorError::Io)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let why = if stderr.is_empty() {
            "it printed nothing".to_string()
        } else {
            stderr
        };
        return Err(ConductorError::TicketSync(format!(
            "gh issue comment on {repo_slug}#{issue_number} failed ({}): {why}",
            output.status
        )));
    }
    write.map_err(ConductorError::Io)?;
    let url = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("https://"))
        .map(str::to_string);
    Ok(url)
}

/// Close a GitHub issue as completed with a comment, via the `gh` CLI (#3891).
pub fn close_issue_with_comment(
    owner: &str,
    repo: &str,
    issue_number: &str,
    comment: &str,
) -> Result<()> {
    close_issue_as_completed(owner, repo, issue_number, Some(comment))
}

fn close_issue_as_completed(
    owner: &str,
    repo: &str,
    issue_number: &str,
    comment: Option<&str>,
) -> Result<()> {
    let repo_slug = repo_slug(owner, repo);
    let mut args = vec![
        "issue",
        "close",
        issue_number,
        "--repo",
        &repo_slug,
        "--reason",
        "completed",
    ];
    if let Some(comment) = comment {
        args.extend(["--comment", comment]);
    }
    run_gh(&args)?;
    Ok(())
}

/// Squash-merge a PR via the `gh` CLI. Deletes the remote branch after merge.
pub fn squash_merge_pr(owner: &str, repo: &str, pr_number: i64) -> Result<()> {
    let repo_slug = repo_slug(owner, repo);
    let pr_str = pr_number.to_string();
    run_gh(&[
        "pr",
        "merge",
        &pr_str,
        "--repo",
        &repo_slug,
        "--squash",
        "--delete-branch",
    ])?;
    Ok(())
}

/// Add a label to a PR via the `gh` CLI.
pub fn add_pr_label(owner: &str, repo: &str, pr_number: i64, label: &str) -> Result<()> {
    let repo_slug = repo_slug(owner, repo);
    let pr_str = pr_number.to_string();
    run_gh(&[
        "pr",
        "edit",
        &pr_str,
        "--repo",
        &repo_slug,
        "--add-label",
        label,
    ])?;
    Ok(())
}

/// Create a PR with a specific title and body via the `gh` CLI.
/// When `base` is `Some`, the PR targets that branch instead of the repo default.
/// Returns the PR URL.
pub fn create_pr_with_body(
    owner: &str,
    repo: &str,
    branch: &str,
    title: &str,
    body: &str,
    base: Option<&str>,
) -> Result<String> {
    let repo_slug = repo_slug(owner, repo);
    let mut args = vec![
        "pr", "create", "--repo", &repo_slug, "--head", branch, "--title", title, "--body", body,
    ];
    if let Some(b) = base {
        args.push("--base");
        args.push(b);
    }
    let output = run_gh(&args)?;
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(url)
}

/// Extract the PR number from a GitHub PR URL (e.g. `https://github.com/owner/repo/pull/123`).
pub fn parse_pr_number_from_url(url: &str) -> Option<i64> {
    let segment = url.rsplit('/').next()?;
    segment.parse().ok()
}

/// Fetch the head branch name for a given PR number in the repo identified by `remote_url`.
///
/// Uses `gh pr view <pr_number> --repo <owner>/<repo> --json headRefName --jq '.headRefName'`.
/// Returns a `ConductorError` if the remote is not a GitHub URL, the PR is not found,
/// or `gh` fails.
pub fn get_pr_head_branch(remote_url: &str, pr_number: i64) -> Result<String> {
    let Some((owner, repo)) = parse_github_remote(remote_url) else {
        return Err(ConductorError::TicketSync(format!(
            "remote URL is not a GitHub URL: {remote_url}"
        )));
    };
    let slug = repo_slug(&owner, &repo);
    let pr_str = pr_number.to_string();
    let output = run_gh(&[
        "pr",
        "view",
        &pr_str,
        "--repo",
        &slug,
        "--json",
        "headRefName",
        "--jq",
        ".headRefName",
    ])?;
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() {
        return Err(ConductorError::TicketSync(format!(
            "PR #{pr_number} not found in {slug}"
        )));
    }
    Ok(branch)
}

/// Get on-diff review comments on a PR via the `gh` CLI.
/// Returns `true` if there are unresolved review comments with file positions.
pub fn has_on_diff_comments(owner: &str, repo: &str, pr_number: i64) -> Result<bool> {
    let repo_slug = repo_slug(owner, repo);
    let pr_str = pr_number.to_string();
    let output = run_gh(&[
        "api",
        &format!("repos/{repo_slug}/pulls/{pr_str}/comments"),
        "--jq",
        "length",
    ])?;
    let count_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let count: i64 = count_str.parse().unwrap_or(0);
    Ok(count > 0)
}

/// Detect the PR number for a branch. Returns (pr_number, pr_url).
pub fn detect_pr(owner: &str, repo: &str, branch: &str) -> Result<Option<(i64, String)>> {
    let slug = repo_slug(owner, repo);
    let output = run_gh(&[
        "pr",
        "list",
        "--repo",
        &slug,
        "--head",
        branch,
        "--json",
        "number,url",
        "--limit",
        "1",
    ])?;

    let json: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
        .map_err(|e| ConductorError::TicketSync(format!("failed to parse gh output: {e}")))?;
    if let Some(first) = json.first() {
        let number = first.get("number").and_then(|v| v.as_i64());
        let url = first
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(n) = number {
            return Ok(Some((n, url)));
        }
    }
    Ok(None)
}

/// Marker embedded in sticky comments so we can find them later.
pub const COST_COMMENT_MARKER: &str = "<!-- conductor-cost-summary -->";

/// Find the comment ID of an existing sticky cost-summary comment on a PR.
/// Returns `None` if no such comment exists yet.
pub fn find_sticky_comment(
    owner: &str,
    repo: &str,
    pr_number: i64,
    token: Option<&str>,
) -> Result<Option<i64>> {
    let slug = repo_slug(owner, repo);
    let pr_str = pr_number.to_string();
    // Fetch issue comments (not review comments) and search for the marker
    let output = run_gh_with_token(
        &[
            "api",
            &format!("repos/{slug}/issues/{pr_str}/comments"),
            "--jq",
            &format!("[.[] | select(.body | contains(\"{COST_COMMENT_MARKER}\"))] | first | .id"),
        ],
        token,
    )?;
    let id_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if id_str.is_empty() || id_str == "null" {
        return Ok(None);
    }
    Ok(id_str.parse::<i64>().ok())
}

/// Create or update the sticky cost-summary comment on a PR.
/// If a comment with the marker already exists, it is edited in place;
/// otherwise a new comment is created.
///
/// When `token` is `Some`, the comment is posted under the corresponding
/// identity (e.g. a GitHub App bot). When `None`, falls back to the
/// default `gh` CLI user.
pub fn upsert_sticky_comment(
    owner: &str,
    repo: &str,
    pr_number: i64,
    body: &str,
    token: Option<&str>,
) -> Result<()> {
    let slug = repo_slug(owner, repo);

    match find_sticky_comment(owner, repo, pr_number, token)? {
        Some(comment_id) => {
            // Edit existing comment
            let comment_id_str = comment_id.to_string();
            run_gh_with_token(
                &[
                    "api",
                    "--method",
                    "PATCH",
                    &format!("repos/{slug}/issues/comments/{comment_id_str}"),
                    "-f",
                    &format!("body={body}"),
                ],
                token,
            )?;
        }
        None => {
            // Create new comment
            let pr_str = pr_number.to_string();
            run_gh_with_token(
                &[
                    "api",
                    "--method",
                    "POST",
                    &format!("repos/{slug}/issues/{pr_str}/comments"),
                    "-f",
                    &format!("body={body}"),
                ],
                token,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_owner_that_gh_could_read_as_a_flag_is_refused() {
        for bad in ["", "--json", "-q", "a b", "acme/x", "a;b", "--template=x"] {
            assert!(validate_github_owner(bad).is_err(), "{bad:?}");
            assert!(
                discover_github_repos_up_to(Some(bad), 1).is_err(),
                "{bad:?}"
            );
        }
        for ok in ["acme", "my-org", "a_b", "a.b", "Sam99"] {
            assert!(validate_github_owner(ok).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn gh_error_summary_drops_usage_block() {
        let stderr = "invalid argument \"[\\\"bug\\\"\" for \"-l, --label\" flag\n\nCreate an issue on GitHub.\n\nUSAGE\n  gh issue create\n";
        let got = gh_error_summary(stderr);
        assert_eq!(
            got,
            "invalid argument \"[\\\"bug\\\"\" for \"-l, --label\" flag"
        );
        assert!(!got.contains('\n'));
    }

    #[test]
    fn gh_error_summary_single_line_unchanged() {
        assert_eq!(gh_error_summary("boom\n"), "boom");
    }

    #[test]
    fn gh_error_summary_leading_blank_lines() {
        assert_eq!(gh_error_summary("\n\nboom\n\nusage"), "boom");
    }

    use super::*;

    #[test]
    fn rewrite_github_remote_keeps_form() {
        let cases = [
            (
                "https://github.com/old/app.git",
                "https://github.com/new/apple.git",
            ),
            ("https://github.com/old/app", "https://github.com/new/apple"),
            ("git@github.com:old/app.git", "git@github.com:new/apple.git"),
            ("git@github.com:old/app", "git@github.com:new/apple"),
            (
                "ssh://git@github.com/old/app.git",
                "ssh://git@github.com/new/apple.git",
            ),
            (
                "https://tok@github.com/old/app",
                "https://tok@github.com/new/apple",
            ),
        ];
        for (old, want) in cases {
            let got = rewrite_github_remote(old, "new", "apple").unwrap();
            assert_eq!(got, want, "{old}");
            assert_eq!(
                parse_github_remote(&got),
                Some(("new".to_string(), "apple".to_string())),
                "{old}"
            );
        }
    }

    #[test]
    fn rewrite_github_remote_rejects_non_github() {
        assert_eq!(
            rewrite_github_remote("https://gitlab.com/old/app.git", "new", "apple"),
            None
        );
    }

    #[test]
    fn test_normalize_milestone() {
        assert_eq!(normalize_milestone(None), None);
        assert_eq!(normalize_milestone(Some("")), None);
        assert_eq!(normalize_milestone(Some("  \t ")), None);
        assert_eq!(normalize_milestone(Some(" 0.20.0 ")), Some("0.20.0"));
    }

    #[test]
    fn test_check_milestone() {
        let open = vec!["0.20.0".to_string(), "0.21.0".to_string()];
        assert!(check_milestone("0.20.0", &open, "o/r").is_ok());

        let err = check_milestone("0.99.0", &open, "o/r")
            .unwrap_err()
            .to_string();
        assert!(err.contains("'0.99.0' not found in o/r"), "{err}");
        assert!(err.contains("open milestones: 0.20.0, 0.21.0"), "{err}");

        let err = check_milestone("0.20.0", &[], "o/r")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no open milestones"), "{err}");

        let open = vec!["Beta".to_string()];
        assert!(check_milestone("beta", &open, "o/r").is_err());
    }

    #[test]
    fn test_repo_slug() {
        assert_eq!(repo_slug("alice", "my-repo"), "alice/my-repo");
    }

    #[test]
    fn pr_url_is_built_from_a_github_remote() {
        assert_eq!(
            pr_url("git@github.com:acme/app.git", 4790).as_deref(),
            Some("https://github.com/acme/app/pull/4790")
        );
        assert_eq!(
            pr_url("https://github.com/acme/app.git", 12).as_deref(),
            Some("https://github.com/acme/app/pull/12")
        );
        assert_eq!(pr_url("https://gitlab.com/acme/app.git", 12), None);
    }

    #[test]
    fn test_parse_ssh_remote() {
        let (owner, repo) =
            parse_github_remote("git@github.com:devinrosen/conductor-ai.git").unwrap();
        assert_eq!(owner, "devinrosen");
        assert_eq!(repo, "conductor-ai");
    }

    #[test]
    fn test_parse_https_remote() {
        let (owner, repo) =
            parse_github_remote("https://github.com/devinrosen/conductor-ai.git").unwrap();
        assert_eq!(owner, "devinrosen");
        assert_eq!(repo, "conductor-ai");
    }

    #[test]
    fn test_parse_https_no_suffix() {
        let (owner, repo) =
            parse_github_remote("https://github.com/devinrosen/conductor-ai").unwrap();
        assert_eq!(owner, "devinrosen");
        assert_eq!(repo, "conductor-ai");
    }

    #[test]
    fn test_parse_non_github() {
        assert!(parse_github_remote("https://gitlab.com/user/repo.git").is_none());
    }

    #[test]
    fn test_parse_discovered_repo_json() {
        // Simulate the JSON output from `gh repo list --json ...`
        let json = r#"[
            {
                "name": "my-repo",
                "nameWithOwner": "alice/my-repo",
                "description": "A test repo",
                "url": "https://github.com/alice/my-repo",
                "sshUrl": "git@github.com:alice/my-repo.git",
                "defaultBranchRef": {"name": "main"},
                "isPrivate": false
            }
        ]"#;
        let items: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let item = &items[0];
        let default_branch = item["defaultBranchRef"]["name"].as_str().unwrap_or("main");
        assert_eq!(item["name"].as_str().unwrap(), "my-repo");
        assert_eq!(item["nameWithOwner"].as_str().unwrap(), "alice/my-repo");
        assert_eq!(default_branch, "main");
        assert!(!item["isPrivate"].as_bool().unwrap());
    }

    #[test]
    fn test_parse_discovered_repo_null_branch() {
        // Empty repos may have a null defaultBranchRef
        let json = r#"[{"name": "empty", "nameWithOwner": "alice/empty",
                         "description": null, "url": "https://github.com/alice/empty",
                         "sshUrl": "git@github.com:alice/empty.git",
                         "defaultBranchRef": null, "isPrivate": true}]"#;
        let items: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        let item = &items[0];
        let default_branch = item["defaultBranchRef"]["name"].as_str().unwrap_or("main");
        assert_eq!(default_branch, "main");
        assert!(item["isPrivate"].as_bool().unwrap());
    }

    #[test]
    fn test_sync_github_issues_passes_token() {
        // Verify build_gh_cmd wires token correctly — the same path used by sync_github_issues.
        let cmd = build_gh_cmd(
            &[
                "issue",
                "list",
                "--repo",
                "alice/my-repo",
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                "number,title,body,labels,assignees,state,url,milestone",
            ],
            Some("app-token"),
        );
        let gh_token = cmd
            .get_envs()
            .find(|(k, _)| *k == "GH_TOKEN")
            .map(|(_, v)| v);
        assert_eq!(gh_token, Some(Some(std::ffi::OsStr::new("app-token"))));
    }

    #[test]
    fn test_sync_github_issues_no_token() {
        // When token is None, GH_TOKEN must not be set.
        let cmd = build_gh_cmd(&["issue", "list", "--repo", "alice/my-repo"], None);
        let has_gh_token = cmd.get_envs().any(|(k, _)| k == "GH_TOKEN");
        assert!(!has_gh_token);
    }

    #[test]
    fn test_build_gh_cmd_sets_gh_token_when_some() {
        let cmd = build_gh_cmd(&["issue", "list"], Some("my-app-token"));
        let gh_token = cmd
            .get_envs()
            .find(|(k, _)| *k == "GH_TOKEN")
            .map(|(_, v)| v);
        assert_eq!(gh_token, Some(Some(std::ffi::OsStr::new("my-app-token"))));
    }

    #[test]
    fn test_build_gh_cmd_does_not_set_gh_token_when_none() {
        let cmd = build_gh_cmd(&["issue", "list"], None);
        let has_gh_token = cmd.get_envs().any(|(k, _)| k == "GH_TOKEN");
        assert!(!has_gh_token);
    }

    #[test]
    fn test_parse_pr_number_from_url() {
        assert_eq!(
            parse_pr_number_from_url("https://github.com/owner/repo/pull/42"),
            Some(42)
        );
        assert_eq!(
            parse_pr_number_from_url("https://github.com/owner/repo/pull/999"),
            Some(999)
        );
        assert_eq!(
            parse_pr_number_from_url("https://github.com/owner/repo/pull/"),
            None
        );
        assert_eq!(parse_pr_number_from_url("not-a-url"), None);
    }

    #[test]
    fn test_parse_list_open_prs_json() {
        // Exercises the full RawPr -> GithubPr mapping via the real parse_prs_json helper.
        let json = r#"[
            {
                "number": 42,
                "title": "feat: add PR pane",
                "url": "https://github.com/owner/repo/pull/42",
                "author": {"login": "alice"},
                "state": "OPEN",
                "headRefName": "feat/42-add-pr-pane",
                "isDraft": false,
                "reviewDecision": "REVIEW_REQUIRED",
                "statusCheckRollup": [{"conclusion": "SUCCESS"}, {"conclusion": "SUCCESS"}]
            },
            {
                "number": 7,
                "title": "fix: correct typo",
                "url": "https://github.com/owner/repo/pull/7",
                "author": {"login": "bob"},
                "state": "OPEN",
                "headRefName": "fix/7-typo",
                "isDraft": true,
                "reviewDecision": null,
                "statusCheckRollup": [{"conclusion": "FAILURE"}]
            }
        ]"#;

        let prs = parse_prs_json(json);
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 42);
        assert_eq!(prs[0].title, "feat: add PR pane");
        assert_eq!(prs[0].url, "https://github.com/owner/repo/pull/42");
        assert_eq!(prs[0].author, "alice");
        assert_eq!(prs[0].state, "OPEN");
        assert_eq!(prs[0].head_ref_name, "feat/42-add-pr-pane");
        assert!(!prs[0].is_draft);
        assert_eq!(prs[0].review_decision.as_deref(), Some("REVIEW_REQUIRED"));
        assert_eq!(prs[0].ci_status, "passing");
        assert_eq!(prs[1].number, 7);
        assert_eq!(prs[1].url, "https://github.com/owner/repo/pull/7");
        assert_eq!(prs[1].author, "bob");
        assert!(prs[1].is_draft);
        assert!(prs[1].review_decision.is_none());
        assert_eq!(prs[1].ci_status, "failing");
    }

    #[test]
    fn test_parse_list_open_prs_missing_new_fields() {
        // #[serde(default)] must allow old JSON without isDraft/reviewDecision.
        let json = r#"[
            {
                "number": 1,
                "title": "old-style PR",
                "author": {"login": "legacy"},
                "state": "OPEN",
                "headRefName": "feat/1-old"
            }
        ]"#;
        let prs = parse_prs_json(json);
        assert_eq!(prs.len(), 1);
        assert!(!prs[0].is_draft);
        assert!(prs[0].review_decision.is_none());
    }

    #[test]
    fn test_parse_list_open_prs_invalid_json_returns_empty() {
        // Malformed JSON should silently yield an empty list (no panic).
        let prs = parse_prs_json("not json");
        assert!(prs.is_empty());
    }

    // ---------------------------------------------------------------------------
    // build_ticket_input / fetch_milestone_issues JSON parsing
    // ---------------------------------------------------------------------------

    fn make_issue_json(number: u64, title: &str, html_url: &str) -> serde_json::Value {
        serde_json::json!({
            "number": number,
            "title": title,
            "body": "issue body",
            "state": "open",
            "html_url": html_url,
            "url": format!("https://api.github.com/repos/owner/repo/issues/{}", number),
            "labels": [{"name": "bug", "color": "d73a4a"}],
            "assignees": [{"login": "alice"}]
        })
    }

    #[test]
    fn test_build_ticket_input_uses_provided_url() {
        let issue = make_issue_json(42, "Fix the bug", "https://github.com/owner/repo/issues/42");
        let ticket = build_ticket_input(&issue, "https://github.com/owner/repo/issues/42").unwrap();
        assert_eq!(ticket.source_id, "42");
        assert_eq!(ticket.title, "Fix the bug");
        assert_eq!(ticket.url, "https://github.com/owner/repo/issues/42");
        assert_eq!(ticket.source_type, "github");
        assert_eq!(ticket.assignee, Some("alice".to_string()));
        assert_eq!(ticket.labels, vec!["bug"]);
    }

    #[test]
    fn test_build_ticket_input_missing_number_returns_error() {
        let issue = serde_json::json!({
            "title": "No number",
            "body": "",
            "html_url": "https://github.com/owner/repo/issues/99",
            "labels": [],
            "assignees": []
        });
        let result = build_ticket_input(&issue, "https://github.com/owner/repo/issues/99");
        match result {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("missing a valid 'number' field"),
                    "unexpected error: {msg}"
                );
            }
            Ok(_) => panic!("expected an error for missing number field"),
        }
    }

    #[test]
    fn test_fetch_milestone_issues_parses_paginated_output() {
        // Simulate what `gh api --paginate` outputs: each page is a JSON array
        // on its own line. Manually test the parsing logic used in
        // fetch_milestone_issues by splitting lines and deserialising.
        let page1 = serde_json::json!([
            make_issue_json(1, "Issue one", "https://github.com/owner/repo/issues/1"),
            make_issue_json(2, "Issue two", "https://github.com/owner/repo/issues/2"),
        ]);
        let page2 = serde_json::json!([make_issue_json(
            3,
            "Issue three",
            "https://github.com/owner/repo/issues/3"
        ),]);
        let raw = format!("{}\n{}\n", page1, page2);

        let mut all_issues: Vec<serde_json::Value> = Vec::new();
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let page: Vec<serde_json::Value> = serde_json::from_str(line).unwrap();
            all_issues.extend(page);
        }

        let tickets: Vec<_> = all_issues
            .into_iter()
            .map(|issue| {
                let url = issue["html_url"].as_str().unwrap_or("").to_string();
                build_ticket_input(&issue, &url).unwrap()
            })
            .collect();

        assert_eq!(tickets.len(), 3);
        assert_eq!(tickets[0].source_id, "1");
        assert_eq!(tickets[0].url, "https://github.com/owner/repo/issues/1");
        assert_eq!(tickets[1].source_id, "2");
        assert_eq!(tickets[2].source_id, "3");
        // Verify html_url is used, not the api url
        assert!(tickets[0].url.starts_with("https://github.com/"));
        assert!(!tickets[0].url.contains("api.github.com"));
    }

    #[test]
    fn test_fetch_milestone_issues_rejects_issue_with_missing_number() {
        let bad_issue = serde_json::json!({
            "title": "Malformed",
            "body": "",
            "html_url": "https://github.com/owner/repo/issues/0",
            "url": "https://api.github.com/repos/owner/repo/issues/0",
            "labels": [],
            "assignees": []
            // "number" field intentionally absent
        });
        let url = bad_issue["html_url"].as_str().unwrap_or("").to_string();
        let result = build_ticket_input(&bad_issue, &url);
        assert!(result.is_err());
    }

    #[test]
    fn test_merged_branches_for_repo_empty_branches_returns_empty_map() {
        let result = merged_branches_for_repo("git@github.com:owner/repo.git", &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_merged_branches_for_repo_non_github_remote_returns_empty_map() {
        let branches = vec!["feat/my-branch".to_string()];
        let result = merged_branches_for_repo("git@gitlab.com:owner/repo.git", &branches);
        assert!(result.is_empty());
    }

    #[test]
    fn test_merged_branches_for_repo_invalid_remote_returns_empty_map() {
        let branches = vec!["feat/my-branch".to_string()];
        let result = merged_branches_for_repo("not-a-url", &branches);
        assert!(result.is_empty());
    }

    #[test]
    fn the_branch_prs_query_holds_every_branch_and_escapes_it() {
        let branches = ["feat/a".to_string(), "fix/\"b\"".to_string()];
        let query = build_branch_prs_query("me", "repo", &branches);
        assert!(
            query.starts_with(r#"query { repository(owner: "me", name: "repo") {"#),
            "{query}"
        );
        assert!(
            query.contains(r#"b0: pullRequests(headRefName: "feat/a","#),
            "{query}"
        );
        assert!(
            query.contains(r#"b1: pullRequests(headRefName: "fix/\"b\"","#),
            "{query}"
        );
        assert_eq!(query.matches('{').count(), query.matches('}').count());
    }

    #[test]
    fn branch_prs_are_read_by_branch() {
        let branches = ["feat/a".to_string(), "feat/b".to_string()];
        let response = serde_json::json!({"data": {"repository": {
            "b0": {"nodes": [{
                "number": 7, "url": "https://github.com/me/repo/pull/7", "state": "MERGED",
                "mergedAt": "2026-01-02T00:00:00Z", "closedAt": "2026-01-02T00:00:00Z",
                "headRefOid": "abc"
            }]},
            "b1": {"nodes": []}
        }}});

        let found = parse_branch_prs(&response, &branches).unwrap();

        assert_eq!(found.len(), 1);
        let pr = &found["feat/a"][0];
        assert_eq!((pr.number, pr.state), (7, BranchPrState::Merged));
        assert_eq!(pr.merged_at.as_deref(), Some("2026-01-02T00:00:00Z"));
        assert_eq!(pr.head_ref_oid, "abc");
    }

    #[test]
    fn a_partial_answer_about_branch_prs_is_an_error() {
        let branches = ["feat/a".to_string(), "feat/b".to_string()];
        let nodes = serde_json::json!({"nodes": []});
        for response in [
            serde_json::json!({"data": {"repository": {"b0": nodes}}}),
            serde_json::json!({"data": {"repository": null}}),
            serde_json::json!({
                "data": {"repository": {"b0": nodes, "b1": nodes}},
                "errors": [{"message": "timed out"}]
            }),
        ] {
            assert!(
                parse_branch_prs(&response, &branches).is_err(),
                "{response}"
            );
        }
    }

    #[test]
    fn a_remote_that_isnt_github_has_no_branch_prs() {
        let found = prs_for_branches("/tmp/repo.git", &["feat/a".to_string()]).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn test_parse_merged_branches_json_returns_matching_branches() {
        let json = r#"[
            {"headRefName": "feat/123-add-thing", "mergedAt": "2024-01-15T10:00:00Z"},
            {"headRefName": "fix/456-bug", "mergedAt": "2024-01-16T12:00:00Z"},
            {"headRefName": "feat/789-other", "mergedAt": "2024-01-17T08:00:00Z"}
        ]"#;
        let branches = vec!["feat/123-add-thing".to_string(), "fix/456-bug".to_string()];
        let result = parse_merged_branches_json(json, &branches);
        assert_eq!(result.len(), 2);
        assert_eq!(
            result["feat/123-add-thing"].merged_at,
            "2024-01-15T10:00:00Z"
        );
        assert_eq!(result["fix/456-bug"].merged_at, "2024-01-16T12:00:00Z");
        assert!(!result.contains_key("feat/789-other"));
    }

    #[test]
    fn test_parse_merged_branches_json_excludes_non_matching() {
        let json = r#"[
            {"headRefName": "feat/999-unrelated", "mergedAt": "2024-02-01T00:00:00Z"}
        ]"#;
        let branches = vec!["feat/123-add-thing".to_string()];
        let result = parse_merged_branches_json(json, &branches);
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_merged_branches_json_invalid_json_returns_empty() {
        let branches = vec!["feat/123".to_string()];
        let result = parse_merged_branches_json("not valid json", &branches);
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_merged_branches_json_empty_pr_list() {
        let branches = vec!["feat/123".to_string()];
        let result = parse_merged_branches_json("[]", &branches);
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_merged_branches_json_head_oid_and_newest_wins() {
        let json = r#"[
            {"headRefName": "fix/x", "mergedAt": "2024-03-01T00:00:00Z", "headRefOid": "bbb"},
            {"headRefName": "fix/x", "mergedAt": "2024-01-01T00:00:00Z", "headRefOid": "aaa"}
        ]"#;
        let result = parse_merged_branches_json(json, &["fix/x".to_string()]);
        assert_eq!(result.len(), 1);
        assert_eq!(result["fix/x"].head_oid, "bbb");
        assert_eq!(result["fix/x"].merged_at, "2024-03-01T00:00:00Z");
    }

    #[test]
    fn test_parse_merged_branches_json_reads_pr_number() {
        let json = r#"[
            {"headRefName": "fix/x", "mergedAt": "2024-03-01T00:00:00Z", "number": 42}
        ]"#;
        let result = parse_merged_branches_json(json, &["fix/x".to_string()]);
        assert_eq!(result["fix/x"].number, Some(42));
    }

    #[test]
    fn test_parse_merged_branches_json_missing_number_is_none() {
        let json = r#"[
            {"headRefName": "fix/x", "mergedAt": "2024-03-01T00:00:00Z"}
        ]"#;
        let result = parse_merged_branches_json(json, &["fix/x".to_string()]);
        assert_eq!(result["fix/x"].number, None);
    }

    #[test]
    fn test_parse_milestones_pairs_across_pages() {
        let raw = r#"[{"number":3,"title":"0.22.0"},{"number":65,"title":"0.23.0"}]"#;
        assert_eq!(
            parse_milestones(raw).unwrap(),
            vec![(3, "0.22.0".to_string()), (65, "0.23.0".to_string())]
        );
        // Two pages, concatenated or on separate lines.
        let pages = "[{\"number\":1,\"title\":\"a\"}]\n[{\"number\":2,\"title\":\"b\"}]";
        assert_eq!(parse_milestones(pages).unwrap().len(), 2);
        assert!(parse_milestones("").unwrap().is_empty());
    }

    #[test]
    fn test_pr_closes_issue_via_references_keyword_and_url() {
        let by_ref = serde_json::json!({"number": 9, "body": "",
            "closingIssuesReferences": [{"number": 42}]});
        assert!(pr_closes_issue(&by_ref, 42));
        assert!(!pr_closes_issue(&by_ref, 43));

        let by_kw = serde_json::json!({"number": 9, "body": "Closes #42.\nAlso refs #7"});
        assert!(pr_closes_issue(&by_kw, 42));
        assert!(!pr_closes_issue(&by_kw, 4));
        assert!(!pr_closes_issue(&by_kw, 7), "a bare mention doesn't close");

        let by_url = serde_json::json!({"number": 9,
            "body": "fixes: https://github.com/o/r/issues/42"});
        assert!(pr_closes_issue(&by_url, 42));

        let prefix = serde_json::json!({"number": 9, "body": "Closes #420"});
        assert!(!pr_closes_issue(&prefix, 42));
    }

    #[test]
    fn test_pr_closing_issue_returns_first_match() {
        let json = r#"[{"number":5,"body":"unrelated","closingIssuesReferences":[]},
                       {"number":6,"body":"Fixes #42","closingIssuesReferences":[]}]"#;
        let prs = parse_merged_prs(json).unwrap();
        assert_eq!(pr_closing_issue(&prs, 42), Some(6));
        assert_eq!(pr_closing_issue(&prs, 1), None);
        assert!(parse_merged_prs("nope").is_err());
    }

    #[test]
    fn test_merged_pr_matching_by_number_or_branch() {
        let json = r#"[{"number":5,"body":"","headRefName":"feat/tkt-1-x"},
                       {"number":6,"body":"","headRefName":"fix/tkt-2-y"}]"#;
        let prs = parse_merged_prs(json).unwrap();
        assert_eq!(merged_pr_matching(&prs, Some(6), None), Some(6));
        assert_eq!(
            merged_pr_matching(&prs, None, Some("feat/tkt-1-x")),
            Some(5)
        );
        assert_eq!(
            merged_pr_matching(&prs, Some(7), Some("fix/tkt-2-y")),
            Some(6),
            "the branch matches when the number doesn't"
        );
        assert_eq!(merged_pr_matching(&prs, Some(7), Some("feat/other")), None);
        assert_eq!(merged_pr_matching(&prs, None, None), None);
    }

    #[test]
    fn test_parse_issue_text_with_and_without_labels() {
        let issue = parse_issue_text(
            br#"{"title":"T","body":"B","labels":[{"id":"1","name":"design-ok"},{"name":"bug"}],
                "comments":[{"author":{"login":"a"},"body":"hi"},{"author":null,"body":"gone"}]}"#,
            "7",
        )
        .unwrap();
        assert_eq!(issue.title, "T");
        assert_eq!(issue.body, "B");
        assert_eq!(issue.labels, ["design-ok", "bug"]);
        assert_eq!(issue.comments.len(), 2);
        assert_eq!(issue.comments[0].author, "a");
        assert_eq!(issue.comments[1].author, "");

        let bare = parse_issue_text(br#"{"title":"T","body":"B","comments":[]}"#, "7").unwrap();
        assert!(bare.labels.is_empty());
        let err = parse_issue_text(b"not json", "7").unwrap_err();
        assert!(err.to_string().contains("gh issue view 7"), "{err}");
    }

    #[test]
    fn test_parse_issue_start_facts() {
        let issue = parse_issue_start_facts(
            br#"{"title":"T","body":"B","labels":[{"id":1,"name":"needs-triage"},{"name":"bug"}],
                "user":{"login":"octocat","id":1},"author_association":"NONE"}"#,
            "7",
        )
        .unwrap();
        assert_eq!(issue.title, "T");
        assert_eq!(issue.body, "B");
        assert_eq!(issue.labels, ["needs-triage", "bug"]);
        assert_eq!(issue.author.as_deref(), Some("octocat"));
        assert_eq!(issue.author_association.as_deref(), Some("NONE"));

        let gone =
            parse_issue_start_facts(br#"{"title":"T","body":null,"labels":[],"user":null}"#, "7")
                .unwrap();
        assert_eq!(gone.body, "");
        assert!(gone.labels.is_empty());
        assert_eq!(gone.author, None, "a deleted account has no login");
        assert_eq!(gone.author_association, None);

        let err = parse_issue_start_facts(b"not json", "7").unwrap_err();
        assert!(err.to_string().contains("issue 7"), "{err}");
    }

    #[test]
    fn test_parse_closed_as_completed() {
        assert!(
            parse_closed_as_completed(r#"{"state":"CLOSED","stateReason":"COMPLETED"}"#).unwrap()
        );
        assert!(
            !parse_closed_as_completed(r#"{"state":"CLOSED","stateReason":"NOT_PLANNED"}"#)
                .unwrap()
        );
        assert!(!parse_closed_as_completed(r#"{"state":"OPEN","stateReason":null}"#).unwrap());
    }

    #[test]
    fn test_parse_pr_closed_unmerged() {
        assert!(parse_pr_closed_unmerged(r#"{"state":"CLOSED"}"#).unwrap());
        assert!(!parse_pr_closed_unmerged(r#"{"state":"MERGED"}"#).unwrap());
        assert!(!parse_pr_closed_unmerged(r#"{"state":"OPEN"}"#).unwrap());
        assert!(parse_pr_closed_unmerged("not json").is_err());
    }

    #[test]
    fn a_partial_graphql_answer_is_kept_and_one_without_data_is_an_error() {
        let partial = br#"{"data":{"r0":null},"errors":[{"type":"NOT_FOUND"}]}"#;
        let kept = parse_graphql_output(false, partial, b"gh: Could not resolve").unwrap();
        assert_eq!(kept["errors"][0]["type"], "NOT_FOUND");
        assert!(kept["data"].is_object());

        let error = |success, stdout: &[u8], stderr: &[u8]| {
            parse_graphql_output(success, stdout, stderr)
                .unwrap_err()
                .to_string()
        };
        assert!(error(false, b"", b"HTTP 502\n").contains("HTTP 502"));
        let limited = br#"{"errors":[{"type":"RATE_LIMITED"}]}"#;
        assert!(error(true, limited, b"").contains("RATE_LIMITED"));
        assert!(error(true, b"not json", b"").contains("failed to parse"));
        assert!(error(true, br#"{"data":null}"#, b"").contains("no data"));
    }
}
