use crate::forgejo::{
    ApiError, ConnectedUser, ParsedRemote, Response, Result, decode, delete_token_in,
    load_token_in, new_http_agent, read_limited, read_raw_remotes, retry_after_seconds,
    save_token_in, valid_repo, valid_token,
};
use crate::issues::IssueUser;
use crate::pull_requests::{
    PullRequestComment, PullRequestDetail, PullRequestDiscussion, PullRequestPage,
    PullRequestQuery, PullRequestSummary, has_local_filter, matches_query,
    normalize_pr_query_state, normalize_pr_state,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};
use url::Url;

const API: &str = "https://api.bitbucket.org/2.0/";
const KEYCHAIN_SERVICE: &str = "gitilla";
const KEYCHAIN_ACCOUNT: &str = "bitbucket:https://bitbucket.org/";
const MAX_COMMENT_PAGES: u32 = 6;
// Descriptions are left out: they can push a page past the response size limit.
const PULL_LIST_FIELDS: &str = "next,values.id,values.title,values.state,values.draft,\
values.comment_count,values.created_on,values.updated_on,\
values.author.display_name,values.author.nickname,\
values.reviewers.display_name,values.reviewers.nickname,\
values.source.branch.name,values.source.commit.hash,values.source.repository.full_name,\
values.destination.branch.name,values.destination.repository.full_name";
const COMMENT_FIELDS: &str = "next,values.id,values.content.raw,values.created_on,\
values.updated_on,values.deleted,values.pending,values.parent.id,\
values.inline.path,values.inline.from,values.inline.to,\
values.user.display_name,values.user.nickname,values.user.account_id";

#[derive(Default)]
pub struct Bitbucket {
    // `None` until the keychain is read. Holding the lock while reading it keeps parallel
    // requests from opening several keychain prompts.
    token: Mutex<Option<Option<String>>>,
    http: OnceLock<ureq::Agent>,
}

#[derive(Debug, Deserialize)]
pub struct Target {
    path: String,
    remote: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Remote {
    name: String,
    project: String,
}

#[derive(Deserialize)]
struct ApiAccount {
    display_name: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    nickname: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
}

impl ApiAccount {
    fn handle(&self) -> &str {
        self.nickname
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&self.display_name)
    }

    fn connected_username(&self) -> &str {
        self.username
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| self.handle())
    }
}

impl From<ApiAccount> for IssueUser {
    fn from(account: ApiAccount) -> Self {
        Self {
            username: account.handle().to_owned(),
            name: Some(account.display_name),
            avatar_url: None,
        }
    }
}

#[derive(Deserialize)]
struct ApiBranch {
    name: String,
}

#[derive(Deserialize)]
struct ApiCommit {
    hash: String,
}

#[derive(Deserialize)]
struct ApiRepository {
    full_name: String,
}

#[derive(Deserialize)]
struct ApiEndpoint {
    branch: ApiBranch,
    #[serde(default)]
    commit: Option<ApiCommit>,
    // Missing once the fork behind the pull request is deleted.
    #[serde(default)]
    repository: Option<ApiRepository>,
}

#[derive(Default, Deserialize)]
struct ApiText {
    #[serde(default)]
    raw: String,
}

#[derive(Deserialize)]
struct ApiParticipant {
    #[serde(default)]
    user: Option<ApiAccount>,
}

#[derive(Deserialize)]
struct ApiPull {
    id: u64,
    title: String,
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    comment_count: u64,
    created_on: String,
    #[serde(default)]
    updated_on: Option<String>,
    #[serde(default)]
    author: Option<ApiAccount>,
    // A `fields` filter can drop empty lists altogether.
    #[serde(default)]
    reviewers: Vec<ApiAccount>,
    // The description and the participants are only part of a single pull request.
    #[serde(default)]
    summary: Option<ApiText>,
    #[serde(default)]
    participants: Vec<ApiParticipant>,
    source: ApiEndpoint,
    destination: ApiEndpoint,
}

#[derive(Deserialize)]
struct ApiParent {
    id: u64,
}

#[derive(Deserialize)]
struct ApiInline {
    path: String,
    #[serde(default)]
    from: Option<u64>,
    #[serde(default)]
    to: Option<u64>,
}

#[derive(Deserialize)]
struct ApiComment {
    id: u64,
    #[serde(default)]
    user: Option<ApiAccount>,
    #[serde(default)]
    content: ApiText,
    created_on: String,
    #[serde(default)]
    updated_on: Option<String>,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    parent: Option<ApiParent>,
    #[serde(default)]
    inline: Option<ApiInline>,
}

#[derive(Deserialize)]
struct ApiPage<T> {
    // A `fields` filter can drop `values` altogether when the list is empty.
    #[serde(default = "Vec::new")]
    values: Vec<T>,
    #[serde(default)]
    next: Option<String>,
}

fn project(remote: &ParsedRemote) -> Option<&str> {
    // SSH remotes can also use a subdomain, such as ssh.bitbucket.org or altssh.bitbucket.org.
    ((remote.host == "bitbucket.org" || remote.host.ends_with(".bitbucket.org"))
        && valid_repo(&remote.raw_path))
    .then_some(remote.raw_path.as_str())
}

fn pull_url(project: &str, id: u64) -> String {
    format!("https://bitbucket.org/{project}/pull-requests/{id}")
}

fn pull_summary(pull: ApiPull, project: &str) -> PullRequestSummary {
    let from_fork = match (&pull.source.repository, &pull.destination.repository) {
        (Some(source), Some(target)) => !source.full_name.eq_ignore_ascii_case(&target.full_name),
        _ => true,
    };
    PullRequestSummary {
        number: pull.id,
        title: pull.title,
        state: match pull.state.as_str() {
            "DECLINED" | "SUPERSEDED" => "closed".into(),
            state => normalize_pr_state(state, false),
        },
        draft: pull.draft,
        source_branch: pull.source.branch.name,
        target_branch: pull.destination.branch.name,
        // Bitbucket repositories have no numeric id. These only say whether the two are the same.
        source_project_id: Some(from_fork.into()),
        target_project_id: Some(0),
        sha: pull.source.commit.map(|commit| commit.hash),
        author: pull.author.map(Into::into),
        reviewers: pull.reviewers.into_iter().map(Into::into).collect(),
        labels: Vec::new(),
        comments_count: pull.comment_count,
        created_at: pull.created_on,
        updated_at: pull.updated_on,
        web_url: pull_url(project, pull.id),
    }
}

/// Bitbucket stamps a new comment's `updated_on` a few milliseconds after its `created_on`.
fn was_edited(created: &str, updated: &str) -> bool {
    let split = |raw: &str| Some((raw.get(..17)?.to_owned(), raw.get(17..26)?.parse::<f64>().ok()?));
    match (split(created), split(updated)) {
        (Some((minute, from)), Some((other, to))) => minute != other || to - from > 1.0,
        _ => created != updated,
    }
}

/// Turns what only Bitbucket understands into plain Markdown: mentions are written as `@{account-id}`,
/// and links can carry display hints such as `{: data-inline-card='' }`. Unknown ids stay as they are.
fn plain_markdown(mut text: String, names: &HashMap<String, String>) -> String {
    const HINT: &str = "{: data-";
    let mut from = 0;
    while let Some(start) = text[from..].find(HINT).map(|at| from + at) {
        from = start;
        match text[start..].find(['}', '\n']).map(|at| start + at) {
            Some(end) if text[end..].starts_with('}') => text.replace_range(start..=end, ""),
            _ => from += HINT.len(),
        }
    }
    if !text.contains("@{") {
        return text;
    }
    names.iter().fold(text, |text, (id, name)| {
        text.replace(&format!("@{{{id}}}"), &format!("@{name}"))
    })
}

/// Groups replies under the comment that started the thread. Comments arrive oldest first.
fn discussions(
    comments: Vec<ApiComment>,
    names: &HashMap<String, String>,
    pull_url: &str,
) -> Vec<PullRequestDiscussion> {
    let mut roots: HashMap<u64, u64> = HashMap::new();
    let mut threads: Vec<PullRequestDiscussion> = Vec::new();
    for comment in comments {
        let root = comment.parent.as_ref().map_or(comment.id, |parent| {
            roots.get(&parent.id).copied().unwrap_or(parent.id)
        });
        roots.insert(comment.id, root);
        // A deleted comment can still have replies, so it only counts for the grouping.
        if comment.deleted || comment.pending {
            continue;
        }
        let root = root.to_string();
        let edited = comment
            .updated_on
            .filter(|updated| was_edited(&comment.created_on, updated));
        let inline = comment.inline;
        let note = PullRequestComment {
            id: comment.id,
            discussion_id: Some(root.clone()),
            author: comment.user.map(Into::into),
            author_association: None,
            body: plain_markdown(comment.content.raw, names),
            created_at: comment.created_on,
            updated_at: edited,
            web_url: Some(format!("{pull_url}#comment-{}", comment.id)),
            system: false,
            resolvable: false,
            resolved: false,
            line: inline.as_ref().and_then(|inline| inline.to),
            old_line: inline.as_ref().and_then(|inline| inline.from),
            file_path: inline.map(|inline| inline.path),
        };
        match threads.iter_mut().find(|thread| thread.id == root) {
            Some(thread) => thread.notes.push(note),
            None => threads.push(PullRequestDiscussion {
                id: root,
                individual_note: false,
                can_reply: false,
                notes: vec![note],
            }),
        }
    }
    threads
}

/// Redirects come back as an error, so the token is never forwarded.
fn get(state: &Bitbucket, url: &Url, token: &str) -> Result<Response> {
    let mut response = state
        .http
        .get_or_init(new_http_agent)
        .get(url.as_str())
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", "Gitilla")
        .call()
        .map_err(|_| ApiError::new("network"))?;
    let status = response.status().as_u16();
    let headers: HashMap<String, String> = response
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_ascii_lowercase(), v.to_str().ok()?.to_owned())))
        .collect();
    let (body, truncated) =
        read_limited(response.body_mut().as_reader()).map_err(|_| ApiError::new("network"))?;
    let code = match status {
        200..=299 => {
            return Ok(Response {
                headers,
                body,
                truncated,
            });
        }
        300..=399 => "redirect",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        429 => "rate_limit",
        500..=599 => "server",
        _ => "invalid_request",
    };
    let mut error = ApiError::new(code);
    if status == 429 {
        error.retry_after = retry_after_seconds(&headers);
    }
    Err(error)
}

fn stored_token(state: &Bitbucket) -> Result<String> {
    let mut token = state.token.lock().map_err(|_| ApiError::new("internal"))?;
    if token.is_none() {
        *token = Some(load_token_in(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)?);
    }
    token
        .clone()
        .flatten()
        .ok_or_else(|| ApiError::new("not_connected"))
}

struct RepoApi<'a> {
    state: &'a Bitbucket,
    base: &'a str,
    project: String,
    token: String,
}

impl<'a> RepoApi<'a> {
    fn new(state: &'a Bitbucket, target: &Target) -> Result<Self> {
        let remotes = read_raw_remotes(&target.path)?;
        let remote = remotes
            .iter()
            .find(|remote| remote.name == target.remote)
            .ok_or_else(|| ApiError::new("remote_missing"))?;
        Ok(Self {
            state,
            base: API,
            project: project(remote)
                .ok_or_else(|| ApiError::new("invalid_remote"))?
                .to_owned(),
            token: stored_token(state)?,
        })
    }

    fn get<T: DeserializeOwned>(&self, tail: &[&str], query: &[(&str, &str)]) -> Result<T> {
        let mut url = Url::parse(&format!("{}repositories/{}", self.base, self.project))
            .map_err(|_| ApiError::new("invalid_remote"))?;
        url.path_segments_mut()
            .map_err(|_| ApiError::new("internal"))?
            .extend(tail);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let response = get(self.state, &url, &self.token)?;
        // The middle was cut out, and what is left can still parse with comments missing.
        if response.truncated {
            return Err(ApiError::new("invalid_response"));
        }
        decode(response)
    }

    fn pulls(&self, query: &PullRequestQuery) -> Result<PullRequestPage> {
        let states: &[&str] = match normalize_pr_query_state(&query.state) {
            "open" => &["OPEN"],
            "merged" => &["MERGED"],
            "closed" => &["DECLINED", "SUPERSEDED"],
            _ => &["OPEN", "MERGED", "DECLINED", "SUPERSEDED"],
        };
        // shortcut: filters look through 150 pull requests per page shown, as for Forgejo; send them
        // as a Bitbucket `q` filter if that turns out too few.
        let attempts = if has_local_filter(query) { 3 } else { 1 };
        let mut page = query.page.max(1);
        let mut items = Vec::new();
        let mut next_page = None;
        for _ in 0..attempts {
            let number = page.to_string();
            let mut params: Vec<_> = states.iter().map(|state| ("state", *state)).collect();
            params.extend([
                ("sort", "-updated_on"),
                ("pagelen", "50"),
                ("page", number.as_str()),
                ("fields", PULL_LIST_FIELDS),
            ]);
            let found: ApiPage<ApiPull> = self.get(&["pullrequests"], &params)?;
            items.extend(
                found
                    .values
                    .into_iter()
                    .map(|pull| pull_summary(pull, &self.project))
                    .filter(|item| matches_query(item, query)),
            );
            next_page = found.next.map(|_| page + 1);
            match next_page {
                Some(next) if items.len() < 20 => page = next,
                _ => break,
            }
        }
        Ok(PullRequestPage { items, next_page })
    }

    fn comments(&self, id: &str) -> Result<Vec<ApiComment>> {
        let mut all = Vec::new();
        // shortcut: the first 600 comments; past that the panel shows its "open in browser" note.
        for page in 1..=MAX_COMMENT_PAGES {
            let found: ApiPage<ApiComment> = self.get(
                &["pullrequests", id, "comments"],
                &[
                    ("pagelen", "100"),
                    ("page", &page.to_string()),
                    ("fields", COMMENT_FIELDS),
                ],
            )?;
            all.extend(found.values);
            if found.next.is_none() {
                break;
            }
        }
        Ok(all)
    }

    fn pull(&self, number: u64) -> Result<PullRequestDetail> {
        let id = number.to_string();
        let (pull, comments) = std::thread::scope(|scope| {
            let comments = scope.spawn(|| self.comments(&id));
            let pull = self.get::<ApiPull>(&["pullrequests", &id], &[]);
            let comments = comments
                .join()
                .unwrap_or_else(|_| Err(ApiError::new("internal")));
            (pull, comments)
        });
        let (mut pull, comments) = (pull?, comments?);
        let people = pull.participants.iter().filter_map(|person| person.user.as_ref());
        let names = people
            .chain(&pull.author)
            .chain(&pull.reviewers)
            .chain(comments.iter().filter_map(|comment| comment.user.as_ref()))
            .filter_map(|user| {
                Some((user.account_id.clone()?, user.handle().to_owned()))
            })
            .collect();
        let body = pull.summary.take().unwrap_or_default().raw;
        Ok(PullRequestDetail {
            body: plain_markdown(body, &names),
            discussions: discussions(comments, &names, &pull_url(&self.project, number)),
            pull_request: pull_summary(pull, &self.project),
        })
    }
}

#[tauri::command]
pub async fn bitbucket_connect(app: tauri::AppHandle, token: String) -> Result<ConnectedUser> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<Bitbucket>();
        let token = token.trim().to_owned();
        if !valid_token(&token) {
            return Err(ApiError::new("invalid_token"));
        }
        let url = Url::parse(&format!("{API}user")).map_err(|_| ApiError::new("internal"))?;
        // Held while Bitbucket checks the token, so a disconnect made meanwhile comes after it and wins.
        let mut cached = state.token.lock().map_err(|_| ApiError::new("internal"))?;
        // Saved only after Bitbucket accepted it.
        let user: ApiAccount = decode(get(&state, &url, &token)?)?;
        save_token_in(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, &token)?;
        *cached = Some(Some(token));
        let username = user.connected_username().to_owned();
        Ok(ConnectedUser {
            name: user.display_name,
            username,
        })
    })
    .await
    .map_err(|_| ApiError::new("internal"))?
}

#[tauri::command]
pub async fn bitbucket_disconnect(app: tauri::AppHandle) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<Bitbucket>();
        let mut cached = state.token.lock().map_err(|_| ApiError::new("internal"))?;
        delete_token_in(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)?;
        *cached = Some(None);
        Ok(())
    })
    .await
    .map_err(|_| ApiError::new("internal"))?
}

#[tauri::command]
pub async fn bitbucket_remotes(path: String) -> Result<Vec<Remote>> {
    tauri::async_runtime::spawn_blocking(move || {
        Ok(read_raw_remotes(&path)?
            .iter()
            .filter_map(|remote| {
                Some(Remote {
                    name: remote.name.clone(),
                    project: project(remote)?.to_owned(),
                })
            })
            .collect())
    })
    .await
    .map_err(|_| ApiError::new("internal"))?
}

#[tauri::command]
pub async fn bitbucket_pr_list(
    app: tauri::AppHandle,
    target: Target,
    query: PullRequestQuery,
) -> Result<PullRequestPage> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<Bitbucket>();
        RepoApi::new(&state, &target)?.pulls(&query)
    })
    .await
    .map_err(|_| ApiError::new("internal"))?
}

#[tauri::command]
pub async fn bitbucket_pr_detail(
    app: tauri::AppHandle,
    target: Target,
    number: u64,
) -> Result<PullRequestDetail> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<Bitbucket>();
        RepoApi::new(&state, &target)?.pull(number)
    })
    .await
    .map_err(|_| ApiError::new("internal"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forgejo::parse_remote_raw;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    const PULL: &str = r#"{"id":7,"title":"Same repo","state":"OPEN","draft":true,"comment_count":3,
        "created_on":"2026-12-30T10:00:00.1+00:00","updated_on":"2026-12-30T11:00:00.1+00:00",
        "author":{"display_name":"Sara Rossi","nickname":"sara","account_id":"712020:a"},
        "reviewers":[{"display_name":"Team Bot"}],"summary":{"raw":"Ask @{712020:a} or @{gone}, [x](https://x.y){: data-inline-card='' }. {: data-open"},
        "source":{"branch":{"name":"feat/x"},"commit":{"hash":"abc123"},"repository":{"full_name":"team/app"}},
        "destination":{"branch":{"name":"main"},"repository":{"full_name":"team/app"}}}"#;

    fn project_of(raw: &str) -> Option<String> {
        let (host, raw_path, origin) = parse_remote_raw(raw)?;
        let remote = ParsedRemote {
            name: "origin".into(),
            host,
            raw_path,
            origin,
        };
        project(&remote).map(str::to_owned)
    }

    fn api<'a>(state: &'a Bitbucket, base: &'a str) -> RepoApi<'a> {
        RepoApi {
            state,
            base,
            project: "team/app".into(),
            token: "secret-token".into(),
        }
    }

    /// Answers one request per route, each with the body whose key is part of the requested path.
    fn serve(
        status: &'static str,
        routes: Vec<(&'static str, String)>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/2.0/", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..routes.len() {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.lines().next().unwrap();
                let body = &routes.iter().find(|(key, _)| path.contains(key)).unwrap().1;
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                requests.push(request);
            }
            requests
        });
        (base, handle)
    }

    #[test]
    fn recognizes_only_bitbucket_cloud_remotes() {
        for raw in [
            "git@bitbucket.org:team/app.git",
            "ssh://git@bitbucket.org/team/app.git",
            "ssh://git@altssh.bitbucket.org:443/team/app.git",
            "git@ssh.bitbucket.org:team/app.git",
            "https://someone@bitbucket.org/team/app.git",
        ] {
            assert_eq!(project_of(raw).as_deref(), Some("team/app"), "{raw}");
        }
        for raw in [
            "https://github.com/team/app.git",
            "https://bitbucket.org.evil.test/team/app.git",
            "git@notbitbucket.org:team/app.git",
            "https://bitbucket.example.com/scm/team/app.git",
            "https://bitbucket.org/team",
        ] {
            assert_eq!(project_of(raw), None, "{raw}");
        }
    }

    #[test]
    fn lists_pulls_with_their_state_and_marks_forks() {
        let fork = PULL
            .replacen("team/app", "sara/app", 1)
            .replace("OPEN", "DECLINED");
        let deleted_fork = PULL
            .replacen(r#"{"full_name":"team/app"}"#, "null", 1)
            .replace("OPEN", "MERGED");
        let body = format!(r#"{{"next":"more","values":[{PULL},{fork},{deleted_fork}]}}"#);
        let (base, server) = serve("200 OK", vec![("pullrequests", body)]);
        let query = PullRequestQuery {
            state: "closed".into(),
            page: 2,
            ..Default::default()
        };
        let page = api(&Bitbucket::default(), &base).pulls(&query).unwrap();
        let request = &server.join().unwrap()[0];
        assert!(request.starts_with(
            "GET /2.0/repositories/team/app/pullrequests?state=DECLINED&state=SUPERSEDED&"
        ));
        assert!(request.contains("&page=2&"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer secret-token")
        );
        assert_eq!(page.next_page, Some(3));
        let first = &page.items[0];
        assert_eq!(first.web_url, "https://bitbucket.org/team/app/pull-requests/7");
        assert_eq!(first.author.as_ref().unwrap().username, "sara");
        assert_eq!(first.reviewers[0].username, "Team Bot");
        assert_eq!(first.sha.as_deref(), Some("abc123"));
        let row = |item: &PullRequestSummary| {
            (
                item.state.clone(),
                item.source_project_id != item.target_project_id,
            )
        };
        let rows: Vec<_> = page.items.iter().map(row).collect();
        assert_eq!(
            rows,
            [
                ("open".into(), false),
                ("closed".into(), true),
                ("merged".into(), true)
            ]
        );
    }

    #[test]
    fn looks_through_more_pages_when_filtering() {
        let other = PULL.replace("sara", "marco");
        let (base, server) = serve(
            "200 OK",
            vec![
                ("&page=1&", format!(r#"{{"next":"more","values":[{other}]}}"#)),
                ("&page=2&", format!(r#"{{"values":[{PULL}]}}"#)),
            ],
        );
        let query = PullRequestQuery {
            author: "Sara".into(),
            ..Default::default()
        };
        let page = api(&Bitbucket::default(), &base).pulls(&query).unwrap();
        server.join().unwrap();
        assert_eq!((page.items.len(), page.next_page), (1, None));
    }

    #[test]
    fn reads_a_pull_with_its_threads() {
        let comment = |id: u64, rest: &str| {
            format!(
                r#"{{"id":{id},"content":{{"raw":"c{id} @{{712020:a}}"}},"user":{{"display_name":"Marco"}},
                "created_on":"2026-12-30T10:00:00.297300+00:00","updated_on":"2026-12-30T10:00:00.302500+00:00"{rest}}}"#
            )
        };
        let comments = [
            comment(1, r#","deleted":true"#),
            comment(2, r#","inline":{"path":"src/a.rs","from":null,"to":4}"#),
            comment(3, r#","parent":{"id":1}"#),
            comment(4, r#","parent":{"id":2}"#),
            comment(5, r#","parent":{"id":4}"#),
            comment(6, r#","pending":true"#),
            comment(8, "").replace("10:00:00.302500", "10:05:00.302500"),
        ]
        .join(",");
        let (base, server) = serve(
            "200 OK",
            vec![
                ("/7/comments", format!(r#"{{"values":[{comments}]}}"#)),
                ("pullrequests/7", PULL.into()),
            ],
        );
        let detail = api(&Bitbucket::default(), &base).pull(7).unwrap();
        server.join().unwrap();
        assert_eq!(detail.body, "Ask @sara or @{gone}, [x](https://x.y). {: data-open");
        let threads: Vec<_> = detail
            .discussions
            .iter()
            .map(|thread| thread.notes.iter().map(|note| note.id).collect::<Vec<_>>())
            .collect();
        assert_eq!(threads, [vec![2, 4, 5], vec![3], vec![8]]);
        let first = &detail.discussions[0].notes[0];
        assert_eq!(first.body, "c2 @sara");
        assert_eq!((first.file_path.as_deref(), first.line), (Some("src/a.rs"), Some(4)));
        assert_eq!(first.updated_at, None);
        assert!(detail.discussions[2].notes[0].updated_at.is_some());
        assert!(detail.discussions.iter().all(|thread| !thread.can_reply));
    }

    #[test]
    fn handles_an_empty_list_and_a_rejected_token() {
        let state = Bitbucket::default();
        let query = PullRequestQuery::default();
        let (base, server) = serve("200 OK", vec![("pullrequests", "{}".into())]);
        assert!(api(&state, &base).pulls(&query).unwrap().items.is_empty());
        server.join().unwrap();
        for (status, code) in [
            ("401 Unauthorized", "unauthorized"),
            // Following this would hit a closed port and report "network" instead.
            ("302 Found\r\nLocation: /2.0/elsewhere", "redirect"),
        ] {
            let (base, server) = serve(status, vec![("pullrequests", String::new())]);
            assert_eq!(api(&state, &base).pulls(&query).unwrap_err().code, code);
            server.join().unwrap();
        }
        // Cut inside a string, this body would still parse.
        let long = format!(r#"{{"values":[],"note":"{}"}}"#, "a".repeat(3 * 1024 * 1024));
        let (base, server) = serve("200 OK", vec![("pullrequests", long)]);
        let error = api(&state, &base).pulls(&query).unwrap_err();
        assert_eq!(error.code, "invalid_response");
        server.join().unwrap();
    }

    #[test]
    fn falls_back_to_display_name_when_nickname_or_username_is_blank() {
        let account = ApiAccount {
            display_name: "Team Bot".into(),
            username: Some("   ".into()),
            nickname: Some("".into()),
            account_id: Some("712020:b".into()),
        };
        assert_eq!(account.handle(), "Team Bot");
        assert_eq!(account.connected_username(), "Team Bot");
        assert_eq!(IssueUser::from(account).username, "Team Bot");
    }
}
