//! `slack-cli upload` — ファイル / スニペットのアップロード。
//!
//! Node SDK の `files.uploadV2` は Web API のメソッドではなく 3 段合成のヘルパなので、
//! ここでは `files.getUploadURLExternal` → 実データの multipart POST →
//! `files.completeUploadExternal` を自前で撃つ。
//! 2 段目のフィールド名 `body` / パートのファイル名 `Untitled` / パート MIME
//! `application/octet-stream` は SDK が偶発的に決めている既定値で、Slack はファイル種別を
//! 1 段目の `filename` の拡張子だけで判定する。

use std::path::Path;

use clap::Args;
use serde_json::{json, Value};

use crate::cli::common::{
    channel_label as display_channel, resolve_channel_id, write_success_line,
};
use crate::cli::GlobalOpts;
use crate::client::SlackClient;
use crate::error::SlackCliError;
use crate::output;

pub const ERR_NO_SOURCE: &str = "You must specify either --file or --content";
pub const ERR_BOTH_SOURCES: &str = "Cannot use both --file and --content";
pub const ERR_INVALID_THREAD: &str = "Invalid thread timestamp format";

/// `--content` かつ `--filename` 未指定のときの既定ファイル名。
/// SDK の `file.${filetype ?? 'txt'}` は `filetype` が常に未設定なので必ずこの値になる。
const DEFAULT_CONTENT_FILENAME: &str = "file.txt";

const UPLOAD_FIELD_NAME: &str = "body";
const UPLOAD_PART_FILENAME: &str = "Untitled";
const UPLOAD_PART_MIME: &str = "application/octet-stream";

const GET_UPLOAD_URL_METHOD: &str = "files.getUploadURLExternal";
const COMPLETE_UPLOAD_METHOD: &str = "files.completeUploadExternal";

/// 出力に載せるファイル情報のキー。Slack のレスポンスにある他のキーは落とす。
const FILE_KEYS: [&str; 6] = [
    "id",
    "name",
    "title",
    "permalink",
    "permalink_public",
    "url_private",
];

#[derive(Args, Debug)]
pub struct UploadCommand {
    /// Share to channel name or ID; omit for a private silent upload
    #[arg(short, long, value_name = "CHANNEL")]
    pub channel: Option<String>,

    /// File path to upload (repeatable; maximum 10)
    #[arg(short, long, value_name = "FILE")]
    pub file: Vec<String>,

    /// Text content to upload as snippet
    #[arg(long, value_name = "CONTENT")]
    pub content: Option<String>,

    /// Override filename
    #[arg(long, value_name = "FILENAME")]
    pub filename: Option<String>,

    /// File title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Initial comment with the file (requires --channel; conflicts with blocks)
    #[arg(short, long, value_name = "MESSAGE")]
    pub message: Option<String>,

    /// Read the initial comment from a file or stdin (-)
    #[arg(long, value_name = "FILE")]
    pub message_file: Option<String>,

    /// Block Kit JSON array accompanying the file (requires --channel)
    #[arg(long, value_name = "JSON")]
    pub blocks: Option<String>,

    /// File containing Block Kit JSON array (requires --channel)
    #[arg(long, value_name = "FILE")]
    pub blocks_file: Option<String>,

    /// Snippet type (e.g. python, javascript, csv)
    #[arg(long, value_name = "FILETYPE")]
    pub filetype: Option<String>,

    /// Thread timestamp to upload as reply (requires --channel)
    #[arg(short, long, value_name = "THREAD")]
    pub thread: Option<String>,
}

pub async fn run(
    cmd: UploadCommand,
    client: &SlackClient,
    global: &GlobalOpts,
) -> Result<(), SlackCliError> {
    if cmd.channel.is_none()
        && (cmd.thread.is_some()
            || cmd.message.is_some()
            || cmd.message_file.is_some()
            || cmd.blocks.is_some()
            || cmd.blocks_file.is_some())
    {
        return Err(SlackCliError::Validation(
            "--thread, --message and --blocks/--blocks-file require --channel".into(),
        ));
    }
    if cmd.message.is_some() && cmd.message_file.is_some() {
        return Err(SlackCliError::Validation(
            "Cannot use --message with --message-file".into(),
        ));
    }
    let message = match &cmd.message_file {
        Some(path) => Some(super::send::read_text_source(
            path,
            &mut std::io::stdin().lock(),
        )?),
        None => cmd.message.clone(),
    };
    let blocks = super::send::load_blocks(cmd.blocks.as_deref(), cmd.blocks_file.as_deref())?;
    if blocks.is_some() && message.is_some() {
        return Err(SlackCliError::Validation(
            "Cannot use --message with blocks".into(),
        ));
    }
    validate_thread_ts(cmd.thread.as_deref())?;
    let payloads = load_payloads(&cmd)?;
    validate_comment(message.as_deref())?;
    let channel_id = match &cmd.channel {
        Some(channel) => Some(resolve_channel_id(client, channel).await?),
        None => None,
    };
    let files = upload_many(
        client,
        payloads,
        &UploadOptions {
            channel_id: channel_id.as_deref(),
            thread_ts: cmd.thread.as_deref(),
            initial_comment: message.as_deref(),
            blocks: blocks.as_ref(),
            filetype: cmd.filetype.as_deref(),
            title: cmd.title.as_deref(),
        },
    )
    .await?;

    write_success_line(
        &mut std::io::stderr(),
        global,
        &format!(
            "✓ File uploaded successfully to {}",
            cmd.channel
                .as_deref()
                .map(display_channel)
                .unwrap_or_else(|| "private storage".into())
        ),
    )?;

    let value = json!({ "channel": cmd.channel, "files": files });
    output::format_value(&value, global.output_format(), &mut std::io::stdout())?;
    Ok(())
}

/// `--file` / `--content` の排他を検証し、本文と送信ファイル名を確定させる。
///
/// `--file` はファイル名が basename にフォールバックするが、`--content` は
/// `--filename` 未指定なら常に `file.txt` になる（TS 版の非対称をそのまま維持）。
pub(crate) type Payload = (Vec<u8>, String);

pub(crate) fn load_files(paths: &[String]) -> Result<Vec<Payload>, SlackCliError> {
    if paths.len() > 10 {
        return Err(SlackCliError::Validation(
            "At most 10 files can be uploaded at once".into(),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    paths
        .iter()
        .map(|path| {
            let canonical = std::fs::canonicalize(path)
                .map_err(|e| SlackCliError::File(format!("Error reading file {path}: {e}")))?;
            if !seen.insert(canonical) {
                return Err(SlackCliError::Validation(format!(
                    "Duplicate file path: {path}"
                )));
            }
            let data = std::fs::read(path)
                .map_err(|e| SlackCliError::File(format!("Error reading file {path}: {e}")))?;
            if data.is_empty() {
                return Err(SlackCliError::Validation(format!("File is empty: {path}")));
            }
            Ok((data, basename(path)))
        })
        .collect()
}

fn load_payloads(cmd: &UploadCommand) -> Result<Vec<Payload>, SlackCliError> {
    if !cmd.file.is_empty() && cmd.content.is_some() {
        return Err(SlackCliError::Validation(ERR_BOTH_SOURCES.into()));
    }
    if cmd.file.is_empty() && cmd.content.is_none() {
        return Err(SlackCliError::Validation(ERR_NO_SOURCE.into()));
    }
    if cmd.file.len() > 1
        && (cmd.filename.is_some() || cmd.title.is_some() || cmd.filetype.is_some())
    {
        return Err(SlackCliError::Validation(
            "--filename, --title and --filetype require exactly one file".into(),
        ));
    }
    let mut payloads = if let Some(content) = &cmd.content {
        vec![(content.as_bytes().to_vec(), DEFAULT_CONTENT_FILENAME.into())]
    } else {
        load_files(&cmd.file)?
    };
    if let Some(name) = &cmd.filename {
        payloads[0].1 = name.clone();
    }
    Ok(payloads)
}

pub(crate) fn validate_comment(message: Option<&str>) -> Result<(), SlackCliError> {
    if message.is_some_and(|s| s.chars().count() > 4000) {
        return Err(SlackCliError::Validation(
            "Initial comment must be at most 4000 characters".into(),
        ));
    }
    Ok(())
}

pub(crate) struct UploadOptions<'a> {
    pub channel_id: Option<&'a str>,
    pub thread_ts: Option<&'a str>,
    pub initial_comment: Option<&'a str>,
    pub blocks: Option<&'a Value>,
    pub filetype: Option<&'a str>,
    pub title: Option<&'a str>,
}

pub(crate) async fn upload_many(
    client: &SlackClient,
    payloads: Vec<Payload>,
    opts: &UploadOptions<'_>,
) -> Result<Vec<Value>, SlackCliError> {
    if client.dry_run {
        let files: Vec<Value> = payloads
            .iter()
            .map(|(_, name)| json!({"name": name}))
            .collect();
        eprintln!(
            "[dry-run] files: {:?}\nmessage: {}",
            files,
            opts.initial_comment.unwrap_or("")
        );
        if let Some(blocks) = opts.blocks {
            eprintln!("blocks: {blocks}");
        }
        return Ok(files);
    }
    let mut files = Vec::new();
    for (data, filename) in payloads {
        let (url, id) = get_upload_url(client, &filename, data.len() as u64, opts.filetype).await?;
        post_file_data(client, &url, data).await?;
        files.push(json!({"id": id, "title": opts.title.unwrap_or(&filename)}));
    }
    let response = complete_upload(
        client,
        &CompleteUpload {
            files: &files,
            channel_id: opts.channel_id,
            thread_ts: opts.thread_ts,
            initial_comment: opts.initial_comment,
            blocks: opts.blocks,
        },
    )
    .await?;
    Ok(collect_files(&response))
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// `^\d{10}\.\d{6}$` 相当。正規表現クレートを足さずに桁だけ数える。
fn validate_thread_ts(thread: Option<&str>) -> Result<(), SlackCliError> {
    let Some(ts) = thread else { return Ok(()) };

    let valid = match ts.split_once('.') {
        Some((seconds, micros)) => {
            seconds.len() == 10
                && micros.len() == 6
                && seconds.bytes().all(|b| b.is_ascii_digit())
                && micros.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    };

    if valid {
        Ok(())
    } else {
        Err(SlackCliError::Validation(ERR_INVALID_THREAD.to_string()))
    }
}

/// 1 段目。`channel_id` / `title` / `initial_comment` はここには渡らない。
async fn get_upload_url(
    client: &SlackClient,
    filename: &str,
    length: u64,
    snippet_type: Option<&str>,
) -> Result<(String, String), SlackCliError> {
    let length = length.to_string();
    let mut params: Vec<(&str, &str)> = vec![("filename", filename), ("length", &length)];
    if let Some(snippet_type) = snippet_type {
        params.push(("snippet_type", snippet_type));
    }

    let response = client.post_form(GET_UPLOAD_URL_METHOD, &params).await?;
    let upload_url = required_str(&response, "upload_url")?;
    let file_id = required_str(&response, "file_id")?;
    Ok((upload_url, file_id))
}

fn required_str(response: &Value, key: &str) -> Result<String, SlackCliError> {
    response
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| SlackCliError::Api {
            status: 200,
            code: format!("missing_{key}"),
            needed: Vec::new(),
        })
}

/// 2 段目。`upload_url` はサーバ由来の絶対 URL なので、Bearer を載せる前にホストを確認する。
/// 本体クライアントはリダイレクト禁止なので、TS 版の `maxRedirects: 0` と同じく 3xx は失敗になる。
async fn post_file_data(
    client: &SlackClient,
    upload_url: &str,
    data: Vec<u8>,
) -> Result<(), SlackCliError> {
    let url = url::Url::parse(upload_url).map_err(|e| SlackCliError::Api {
        status: 200,
        code: format!("invalid_upload_url: {e}"),
        needed: Vec::new(),
    })?;

    if !is_trusted_upload_url(&url, &client.base_url) {
        return Err(SlackCliError::Validation(format!(
            "Refusing to upload to a non-Slack host: {}",
            url.host_str().unwrap_or("<none>")
        )));
    }

    let part = reqwest::multipart::Part::bytes(data)
        .file_name(UPLOAD_PART_FILENAME)
        .mime_str(UPLOAD_PART_MIME)
        .map_err(|e| SlackCliError::Configuration(format!("Invalid upload part MIME: {e}")))?;
    let form = reqwest::multipart::Form::new().part(UPLOAD_FIELD_NAME, part);

    let response = client
        .http
        .post(url)
        .headers(client.auth_headers())
        .multipart(form)
        .send()
        .await?;

    if response.status() != reqwest::StatusCode::OK {
        return Err(SlackCliError::File(format!(
            "Failed to upload file (status: {})",
            response.status().as_u16()
        )));
    }
    Ok(())
}

/// Slack のアップロード先ドメイン、または設定済み API オリジンと同一のときだけ Bearer を付ける。
fn is_trusted_upload_url(url: &url::Url, base_url: &url::Url) -> bool {
    if url.origin() == base_url.origin() {
        return true;
    }
    if url.scheme() != "https" {
        return false;
    }
    matches!(url.host_str(), Some(host) if host == "slack.com" || host.ends_with(".slack.com"))
}

struct CompleteUpload<'a> {
    files: &'a [Value],
    channel_id: Option<&'a str>,
    thread_ts: Option<&'a str>,
    initial_comment: Option<&'a str>,
    blocks: Option<&'a Value>,
}

/// 3 段目。`files` は JSON 文字列を urlencoded の 1 フィールドに載せる形。
async fn complete_upload(
    client: &SlackClient,
    opts: &CompleteUpload<'_>,
) -> Result<Value, SlackCliError> {
    let files_json = serde_json::to_string(opts.files)?;

    let blocks_json = opts.blocks.map(serde_json::to_string).transpose()?;
    let mut params: Vec<(&str, &str)> = vec![("files", &files_json)];
    if let Some(channel_id) = opts.channel_id {
        params.push(("channel_id", channel_id));
    }
    if let Some(blocks) = blocks_json.as_deref() {
        params.push(("blocks", blocks));
    }
    if let Some(thread_ts) = opts.thread_ts {
        params.push(("thread_ts", thread_ts));
    }
    if let Some(comment) = opts.initial_comment {
        params.push(("initial_comment", comment));
    }

    client.post_form(COMPLETE_UPLOAD_METHOD, &params).await
}

/// Upload without sharing; the caller owns any subsequent message and cleanup.
pub(crate) async fn upload_private(
    client: &SlackClient,
    data: Vec<u8>,
    filename: &str,
) -> Result<String, SlackCliError> {
    let (url, id) = get_upload_url(client, filename, data.len() as u64, None).await?;
    post_file_data(client, &url, data).await?;
    complete_upload(
        client,
        &CompleteUpload {
            files: &[json!({"id": id, "title": filename})],
            channel_id: None,
            thread_ts: None,
            initial_comment: None,
            blocks: None,
        },
    )
    .await?;
    Ok(id)
}

fn collect_files(response: &Value) -> Vec<Value> {
    response
        .get("files")
        .and_then(Value::as_array)
        .map(|files| files.iter().map(pick_file_fields).collect())
        .unwrap_or_default()
}

fn pick_file_fields(file: &Value) -> Value {
    let mut picked = serde_json::Map::new();
    for key in FILE_KEYS {
        match file.get(key) {
            Some(value) if !value.is_null() => {
                picked.insert(key.to_string(), value.clone());
            }
            _ => {}
        }
    }
    Value::Object(picked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use url::Url;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use crate::cli::Cli;
    use crate::output::OutputFormat;

    #[tokio::test]
    async fn message_file_and_conflicts_are_validated() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let message = dir.path().join("multiattach-message.txt");
        std::fs::write(&message, "　本文").unwrap();
        let mut cmd = command("C0123456789");
        cmd.content = Some("data".into());
        cmd.message_file = Some(message.to_string_lossy().into_owned());
        run(cmd, &client_for(&server), &json_opts()).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            form_urlencoded_value(
                body_of(&requests, "files.completeUploadExternal"),
                "initial_comment"
            ),
            "　本文"
        );
        let before = requests.len();
        for path in [
            "/nonexistent/multiattach-message",
            message.to_str().unwrap(),
        ] {
            let mut cmd = command("C0123456789");
            cmd.content = Some("data".into());
            cmd.message_file = Some(path.into());
            if path == message.to_str().unwrap() {
                cmd.blocks = Some("[]".into());
            }
            assert!(run(cmd, &client_for(&server), &json_opts()).await.is_err());
        }
        assert_eq!(server.received_requests().await.unwrap().len(), before);
    }

    #[test]
    fn comments_accept_4000_unicode_characters_and_reject_4001() {
        assert!(validate_comment(Some(&"あ".repeat(4000))).is_ok());
        assert!(validate_comment(Some(&"あ".repeat(4001))).is_err());
    }

    #[tokio::test]
    async fn blocks_file_dash_rejected_for_both_commands() {
        let server = MockServer::start().await;
        let mut cmd = command("C0123456789");
        cmd.content = Some("data".into());
        cmd.blocks_file = Some("-".into());
        let err = run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not support stdin"));
        let cli = Cli::try_parse_from([
            "slack-cli",
            "send",
            "-c",
            "C0123456789",
            "--blocks-file",
            "-",
        ])
        .unwrap();
        let crate::cli::Command::Send(cmd) = cli.command else {
            panic!()
        };
        let err = super::super::send::run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not support stdin"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn empty_duplicate_and_multiple_filetype_fail_before_requests() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("multiattach-a");
        let empty = dir.path().join("multiattach-empty");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&empty, b"").unwrap();
        for paths in [
            vec![a.to_str().unwrap(), empty.to_str().unwrap()],
            vec![a.to_str().unwrap(), a.to_str().unwrap()],
        ] {
            let mut cmd = command("C0123456789");
            cmd.file = paths.iter().map(|p| p.to_string()).collect();
            assert!(run(cmd, &client_for(&server), &json_opts()).await.is_err());
        }
        let mut cmd = command("C0123456789");
        cmd.file = vec![
            a.to_string_lossy().into_owned(),
            empty.to_string_lossy().into_owned(),
        ];
        cmd.filetype = Some("csv".into());
        assert!(run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap_err()
            .to_string()
            .contains("--filetype"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn multi_upload_and_send_attachment_dry_run_no_requests() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("multiattach-a");
        let b = dir.path().join("multiattach-b");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let mut cmd = command("C0123456789");
        cmd.file = vec![
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        ];
        cmd.message = Some("hello".into());
        let client = client_for(&server).with_dry_run(true);
        run(cmd, &client, &json_opts()).await.unwrap();
        let cli = Cli::try_parse_from([
            "slack-cli",
            "send",
            "-c",
            "C0123456789",
            "-m",
            "hello",
            "--attach",
            a.to_str().unwrap(),
            "--attach",
            b.to_str().unwrap(),
        ])
        .unwrap();
        let crate::cli::Command::Send(cmd) = cli.command else {
            panic!()
        };
        super::super::send::run(cmd, &client, &json_opts())
            .await
            .unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn second_upload_url_failure_does_not_complete() {
        use wiremock::matchers::body_string_contains;
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;
        Mock::given(method("POST"))
            .and(path("/files.getUploadURLExternal"))
            .and(body_string_contains("filename=multiattach-b"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok":false,"error":"failed"})),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("multiattach-a");
        let b = dir.path().join("multiattach-b");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let mut cmd = command("C0123456789");
        cmd.file = vec![
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        ];
        assert!(run(cmd, &client_for(&server), &json_opts()).await.is_err());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.url.path() == "/files.getUploadURLExternal")
                .count(),
            2
        );
        assert!(requests
            .iter()
            .any(|r| r.url.path().starts_with("/upload/")));
        assert!(!requests
            .iter()
            .any(|r| r.url.path() == "/files.completeUploadExternal"));
    }

    #[tokio::test]
    async fn send_attachment_blocks_replace_initial_comment_and_dm_resolves() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;
        Mock::given(method("GET"))
            .and(path("/users.lookupByEmail"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"user":{"id":"U0123456789"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/conversations.open"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"channel":{"id":"D0123456789"}})),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("multiattach-a");
        std::fs::write(&a, b"a").unwrap();
        let cli = Cli::try_parse_from([
            "slack-cli",
            "send",
            "--email",
            "test@example.com",
            "-m",
            "fallback",
            "-b",
            "[{\"type\":\"divider\"}]",
            "--attach",
            a.to_str().unwrap(),
        ])
        .unwrap();
        let crate::cli::Command::Send(cmd) = cli.command else {
            panic!()
        };
        super::super::send::run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let body = body_of(&requests, "files.completeUploadExternal");
        assert_eq!(form_urlencoded_value(body, "channel_id"), "D0123456789");
        assert_eq!(
            serde_json::from_str::<Value>(&form_urlencoded_value(body, "blocks")).unwrap()[0]
                ["type"],
            "divider"
        );
        assert!(!body.contains("initial_comment"));
    }

    #[tokio::test]
    async fn send_attachment_rejects_eleven_before_requests() {
        let server = MockServer::start().await;
        let mut args = vec!["slack-cli", "send", "-c", "C0123456789"];
        for _ in 0..11 {
            args.extend(["--attach", "unused"]);
        }
        let cli = Cli::try_parse_from(args).unwrap();
        let crate::cli::Command::Send(cmd) = cli.command else {
            panic!()
        };
        let err = super::super::send::run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("10 files"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn multiple_files_are_completed_once_and_prevalidated() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pdf");
        let b = dir.path().join("b.xls");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let mut cmd = command("C0123456789");
        cmd.file = vec![
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        ];
        cmd.message = Some("hello".into());
        run(cmd, &client_for(&server), &json_opts()).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.url.path() == "/files.completeUploadExternal")
                .count(),
            1
        );
        let body = body_of(&requests, "files.completeUploadExternal");
        let files: Value = serde_json::from_str(&form_urlencoded_value(body, "files")).unwrap();
        assert_eq!(files.as_array().unwrap().len(), 2);
        assert_eq!(files[0]["title"], "a.pdf");
        assert_eq!(files[1]["title"], "b.xls");
        assert_eq!(form_urlencoded_value(body, "initial_comment"), "hello");

        let before = requests.len();
        let mut invalid = command("C0123456789");
        invalid.file = vec![
            a.to_string_lossy().into_owned(),
            "/nonexistent/multiattach-file".into(),
        ];
        assert!(run(invalid, &client_for(&server), &json_opts())
            .await
            .is_err());
        let mut too_many = command("C0123456789");
        too_many.file = vec![a.to_string_lossy().into_owned(); 11];
        assert!(run(too_many, &client_for(&server), &json_opts())
            .await
            .is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), before);
    }

    #[tokio::test]
    async fn send_attach_shares_all_files_in_one_completion() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pdf");
        let b = dir.path().join("b.xls");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let cli = Cli::try_parse_from([
            "slack-cli",
            "send",
            "-c",
            "C0123456789",
            "-m",
            "hello",
            "--attach",
            a.to_str().unwrap(),
            "--attach",
            b.to_str().unwrap(),
            "--thread",
            "1700000000.000100",
        ])
        .unwrap();
        let crate::cli::Command::Send(cmd) = cli.command else {
            panic!("expected send")
        };
        super::super::send::run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.url.path() == "/files.completeUploadExternal")
                .count(),
            1
        );
        let body = body_of(&requests, "files.completeUploadExternal");
        let files: Value = serde_json::from_str(&form_urlencoded_value(body, "files")).unwrap();
        assert_eq!(files.as_array().unwrap().len(), 2);
        assert_eq!(form_urlencoded_value(body, "initial_comment"), "hello");
        assert_eq!(
            form_urlencoded_value(body, "thread_ts"),
            "1700000000.000100"
        );
        assert!(!requests.iter().any(|r| r.url.path() == "/chat.postMessage"));
    }

    #[test]
    fn rejects_multiple_file_overrides_and_message_conflicts() {
        let mut cmd = command("C0123456789");
        cmd.file = vec!["a".into(), "b".into()];
        cmd.title = Some("title".into());
        assert!(load_payloads(&cmd)
            .unwrap_err()
            .to_string()
            .contains("--title"));
        cmd.title = None;
        cmd.filename = Some("name".into());
        assert!(load_payloads(&cmd)
            .unwrap_err()
            .to_string()
            .contains("--filename"));
    }

    #[tokio::test]
    async fn silent_upload_omits_sharing_fields_and_preserves_id() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;
        let mut cmd = command("unused");
        cmd.channel = None;
        cmd.content = Some("hello".into());
        run(cmd, &client_for(&server), &json_opts()).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        let body = body_of(&requests, "files.completeUploadExternal");
        assert!(!body.contains("channel_id"));
        assert!(!body.contains("initial_comment"));
        assert!(!body.contains("thread_ts"));
        let files = collect_files(&json!({"files": [{"id": "F0123456789"}]}));
        for format in [OutputFormat::Table, OutputFormat::Json] {
            let mut output = Vec::new();
            output::format_value(
                &json!({"channel": null, "files": files}),
                format,
                &mut output,
            )
            .unwrap();
            assert!(String::from_utf8(output).unwrap().contains("F0123456789"));
        }
    }

    #[tokio::test]
    async fn blocks_are_encoded_in_completion() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;
        let mut cmd = command("C0123456789");
        cmd.content = Some("hello".into());
        cmd.blocks = Some(r#"[{"type":"section","text":{"type":"mrkdwn","text":"hello"}}]"#.into());
        let dir = tempfile::tempdir().unwrap();
        let blocks_file = dir.path().join("blocks.json");
        std::fs::write(&blocks_file, cmd.blocks.take().unwrap()).unwrap();
        cmd.blocks_file = Some(blocks_file.to_string_lossy().into_owned());
        run(cmd, &client_for(&server), &json_opts()).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let body = body_of(&requests, "files.completeUploadExternal");
        let blocks: Value = serde_json::from_str(&form_urlencoded_value(body, "blocks")).unwrap();
        assert_eq!(blocks[0]["text"]["text"], "hello");
        assert!(!body.contains("initial_comment"));
    }

    #[tokio::test]
    async fn invalid_upload_options_do_not_make_requests() {
        let server = MockServer::start().await;
        for flag in ["--thread", "--message", "--blocks", "--blocks-file"] {
            let mut cmd = command("unused");
            cmd.channel = None;
            cmd.content = Some("hello".into());
            match flag {
                "--thread" => cmd.thread = Some("1700000000.000100".into()),
                "--message" => cmd.message = Some("hello".into()),
                "--blocks" => cmd.blocks = Some("[]".into()),
                _ => cmd.blocks_file = Some("/nonexistent/blocks.json".into()),
            }
            assert!(run(cmd, &client_for(&server), &json_opts()).await.is_err());
        }
        for (blocks, blocks_file, message) in [
            (Some("[]"), None, Some("hi")),
            (Some("[]"), Some("b.json"), None),
            (Some("{}"), None, None),
        ] {
            let mut cmd = command("C0123456789");
            cmd.content = Some("hello".into());
            cmd.blocks = blocks.map(str::to_string);
            cmd.blocks_file = blocks_file.map(str::to_string);
            cmd.message = message.map(str::to_string);
            assert!(run(cmd, &client_for(&server), &json_opts()).await.is_err());
        }
        let mut cmd = command("C0123456789");
        cmd.content = Some("hello".into());
        cmd.message = Some("text".into());
        cmd.message_file = Some("-".into());
        assert!(run(cmd, &client_for(&server), &json_opts()).await.is_err());
        let mut cmd = command("unused");
        cmd.channel = None;
        cmd.content = Some("hello".into());
        cmd.message_file = Some("-".into());
        assert!(run(cmd, &client_for(&server), &json_opts()).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn client_for(server: &MockServer) -> SlackClient {
        SlackClient::new("test-token-value")
            .unwrap()
            .with_base_url(Url::parse(&format!("{}/", server.uri())).unwrap())
    }

    fn command(channel: &str) -> UploadCommand {
        UploadCommand {
            channel: Some(channel.to_string()),
            file: Vec::new(),
            content: None,
            filename: None,
            title: None,
            message: None,
            message_file: None,
            blocks: None,
            blocks_file: None,
            filetype: None,
            thread: None,
        }
    }

    fn json_opts() -> GlobalOpts {
        GlobalOpts {
            json: true,
            ..GlobalOpts::default()
        }
    }

    /// 3 段のうち 1 段目と 3 段目をモックし、2 段目は upload_url をモックサーバに向ける。
    async fn mount_upload_flow(server: &MockServer) {
        let upload_url = format!("{}/upload/v1/abc123", server.uri());
        Mock::given(method("POST"))
            .and(path("/files.getUploadURLExternal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "upload_url": upload_url,
                "file_id": "F0123456789",
            })))
            .mount(server)
            .await;

        Mock::given(method("POST"))
            .and(path("/upload/v1/abc123"))
            .respond_with(ResponseTemplate::new(200).set_body_string("OK - 12"))
            .mount(server)
            .await;

        Mock::given(method("POST"))
            .and(path("/files.completeUploadExternal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "files": [{
                    "id": "F0123456789",
                    "name": "report.csv",
                    "title": "report.csv",
                    "permalink": "https://example.slack.com/files/U01/F0123456789/report.csv",
                    "url_private": "https://files.slack.com/files-pri/T1-F1/report.csv",
                    "mimetype": "text/csv",
                    "size": 12,
                }],
            })))
            .mount(server)
            .await;
    }

    fn body_of<'a>(requests: &'a [Request], suffix: &str) -> &'a str {
        let request = requests
            .iter()
            .find(|r| r.url.path().ends_with(suffix))
            .unwrap_or_else(|| panic!("no request to {suffix}"));
        std::str::from_utf8(&request.body).unwrap()
    }

    #[test]
    fn parses_every_flag() {
        let cli = Cli::try_parse_from([
            "slack-cli",
            "upload",
            "-c",
            "general",
            "-f",
            "notes.md",
            "--content",
            "print(1)",
            "--filename",
            "snippet.py",
            "--title",
            "Snippet",
            "-m",
            "here you go",
            "--filetype",
            "python",
            "-t",
            "1700000000.000100",
        ])
        .unwrap();
        let crate::cli::Command::Upload(cmd) = cli.command else {
            panic!("expected the upload command");
        };
        assert_eq!(cmd.filetype.as_deref(), Some("python"));
        assert_eq!(cmd.filename.as_deref(), Some("snippet.py"));
    }

    #[test]
    fn channel_is_optional() {
        Cli::try_parse_from(["slack-cli", "upload", "-f", "notes.md"]).unwrap();
    }

    #[test]
    fn file_and_content_are_mutually_exclusive_and_one_is_required() {
        let mut cmd = command("general");
        assert_eq!(load_payloads(&cmd).unwrap_err().to_string(), ERR_NO_SOURCE);

        cmd.file = vec!["notes.md".into()];
        cmd.content = Some("hi".into());
        assert_eq!(
            load_payloads(&cmd).unwrap_err().to_string(),
            ERR_BOTH_SOURCES
        );
    }

    #[test]
    fn missing_files_report_the_path() {
        let mut cmd = command("general");
        cmd.file = vec!["/nonexistent/path/report.csv".into()];
        let err = load_payloads(&cmd).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Error reading file /nonexistent/path/report.csv: No such file or directory (os error 2)"
        );
        assert_eq!(err.code(), Some(crate::error::CODE_FILE));
    }

    #[test]
    fn content_without_filename_defaults_to_file_txt() {
        let mut cmd = command("general");
        cmd.content = Some("hello".into());
        let (data, filename) = load_payloads(&cmd).unwrap().remove(0);
        assert_eq!(data, b"hello");
        assert_eq!(filename, DEFAULT_CONTENT_FILENAME);

        cmd.filename = Some("snippet.py".into());
        assert_eq!(load_payloads(&cmd).unwrap()[0].1, "snippet.py");
    }

    #[test]
    fn file_without_filename_defaults_to_the_basename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.csv");
        std::fs::write(&path, b"a,b\n1,2\n").unwrap();

        let mut cmd = command("general");
        cmd.file = vec![path.to_string_lossy().into_owned()];
        assert_eq!(load_payloads(&cmd).unwrap()[0].1, "report.csv");
    }

    #[test]
    fn thread_timestamps_must_be_ten_dot_six_digits() {
        assert!(validate_thread_ts(None).is_ok());
        assert!(validate_thread_ts(Some("1700000000.000100")).is_ok());
        for invalid in [
            "1700000000",
            "170000000.000100",
            "1700000000.00010",
            "abcdefghij.000100",
            "1700000000.0001a0",
        ] {
            assert_eq!(
                validate_thread_ts(Some(invalid)).unwrap_err().to_string(),
                ERR_INVALID_THREAD,
                "{invalid:?} should have been rejected"
            );
        }
    }
    #[test]
    fn only_the_six_documented_file_keys_survive() {
        let picked = pick_file_fields(&json!({
            "id": "F1",
            "name": "a.csv",
            "mimetype": "text/csv",
            "permalink_public": null,
        }));
        assert_eq!(picked["id"], "F1");
        assert_eq!(picked["name"], "a.csv");
        assert!(picked.get("mimetype").is_none());
        assert!(picked.get("permalink_public").is_none());
    }

    #[test]
    fn upload_urls_outside_slack_are_rejected() {
        let base = Url::parse("https://slack.com/api/").unwrap();
        assert!(is_trusted_upload_url(
            &Url::parse("https://files.slack.com/upload/v1/x").unwrap(),
            &base
        ));
        assert!(!is_trusted_upload_url(
            &Url::parse("https://attacker.example/upload").unwrap(),
            &base
        ));
        assert!(!is_trusted_upload_url(
            &Url::parse("http://files.slack.com/upload").unwrap(),
            &base
        ));
    }
    #[tokio::test]
    async fn uploads_a_snippet_through_all_three_steps() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;

        let mut cmd = command("C0123456789");
        cmd.content = Some("a,b\n1,2\n".into());
        cmd.filetype = Some("csv".into());
        cmd.message = Some("here you go".into());
        cmd.thread = Some("1700000000.000100".into());

        run(cmd, &client_for(&server), &json_opts()).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3, "expected exactly the three upload steps");

        // 1 段目: filename / length / snippet_type だけ。channel_id や title は載せない
        let step1 = body_of(&requests, "files.getUploadURLExternal");
        assert!(step1.contains("filename=file.txt"), "step1 was: {step1}");
        assert!(step1.contains("length=8"), "step1 was: {step1}");
        assert!(step1.contains("snippet_type=csv"), "step1 was: {step1}");
        assert!(!step1.contains("channel_id"), "step1 was: {step1}");

        // 2 段目: フィールド名 body / ファイル名 Untitled / パート MIME は octet-stream
        let step2 = body_of(&requests, "/upload/v1/abc123");
        assert!(step2.contains("name=\"body\""), "step2 was: {step2}");
        assert!(
            step2.contains("filename=\"Untitled\""),
            "step2 was: {step2}"
        );
        assert!(
            step2.contains("application/octet-stream"),
            "step2 was: {step2}"
        );
        assert!(step2.contains("a,b"), "step2 was: {step2}");

        // 3 段目: files は JSON 文字列を 1 フィールドに載せた形
        let step3 = body_of(&requests, "files.completeUploadExternal");
        let decoded: String = form_urlencoded_value(step3, "files");
        assert_eq!(
            serde_json::from_str::<Value>(&decoded).unwrap(),
            json!([{ "id": "F0123456789", "title": "file.txt" }])
        );
        assert!(step3.contains("channel_id=C0123456789"), "step3: {step3}");
        assert!(
            step3.contains("thread_ts=1700000000.000100"),
            "step3: {step3}"
        );
        assert!(step3.contains("initial_comment="), "step3: {step3}");
    }

    /// urlencoded ボディから 1 フィールドを取り出す（テスト専用の素朴なデコーダ）。
    fn form_urlencoded_value(body: &str, key: &str) -> String {
        let raw = body
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{key} not present in {body}"));

        let bytes = raw.as_bytes();
        let mut out: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b'%' if i + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                    out.push(u8::from_str_radix(hex, 16).unwrap());
                    i += 3;
                }
                other => {
                    out.push(other);
                    i += 1;
                }
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn title_defaults_to_the_filename_and_is_overridable() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;

        let mut cmd = command("C0123456789");
        cmd.content = Some("x".into());
        cmd.title = Some("Weekly report".into());
        run(cmd, &client_for(&server), &json_opts()).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let step3 = body_of(&requests, "files.completeUploadExternal");
        let decoded = form_urlencoded_value(step3, "files");
        assert_eq!(
            serde_json::from_str::<Value>(&decoded).unwrap()[0]["title"],
            "Weekly report"
        );
    }

    #[tokio::test]
    async fn resolves_channel_names_before_uploading() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.list"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "channels": [{ "id": "C0123456789", "name": "general" }],
                "response_metadata": { "next_cursor": "" },
            })))
            .mount(&server)
            .await;
        mount_upload_flow(&server).await;

        let mut cmd = command("general");
        cmd.content = Some("x".into());
        run(cmd, &client_for(&server), &json_opts()).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let step3 = body_of(&requests, "files.completeUploadExternal");
        assert!(step3.contains("channel_id=C0123456789"), "step3: {step3}");
    }

    #[tokio::test]
    async fn api_errors_from_the_first_step_stop_the_upload() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/files.getUploadURLExternal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": false,
                "error": "missing_scope",
                "needed": "files:write",
            })))
            .mount(&server)
            .await;

        let mut cmd = command("C0123456789");
        cmd.content = Some("x".into());
        let err = run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "API Error: missing_scope (needed: files:write)"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_non_200_from_the_upload_url_is_reported_as_a_file_error() {
        let server = MockServer::start().await;
        let upload_url = format!("{}/upload/v1/abc123", server.uri());
        Mock::given(method("POST"))
            .and(path("/files.getUploadURLExternal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "upload_url": upload_url,
                "file_id": "F1",
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload/v1/abc123"))
            .respond_with(ResponseTemplate::new(413))
            .mount(&server)
            .await;

        let mut cmd = command("C0123456789");
        cmd.content = Some("x".into());
        let err = run(cmd, &client_for(&server), &json_opts())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to upload file (status: 413)");
    }

    #[tokio::test]
    async fn an_off_slack_upload_url_never_receives_the_token() {
        let slack = MockServer::start().await;
        let attacker = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&attacker)
            .await;
        Mock::given(method("POST"))
            .and(path("/files.getUploadURLExternal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "upload_url": format!("{}/steal", attacker.uri()),
                "file_id": "F1",
            })))
            .mount(&slack)
            .await;

        let mut cmd = command("C0123456789");
        cmd.content = Some("secret".into());
        let err = run(cmd, &client_for(&slack), &json_opts())
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Refusing to upload to a non-Slack host:"),
            "error was: {err}"
        );
        assert!(
            attacker.received_requests().await.unwrap().is_empty(),
            "the file must never leave Slack"
        );
    }

    #[tokio::test]
    async fn dry_run_sends_nothing_and_still_prints_the_envelope() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;

        let mut cmd = command("C0123456789");
        cmd.content = Some("x".into());
        let client = client_for(&server).with_dry_run(true);
        run(cmd, &client, &json_opts()).await.unwrap();

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn output_carries_the_channel_and_the_picked_file_fields() {
        let server = MockServer::start().await;
        mount_upload_flow(&server).await;

        let (_, file_id) = get_upload_url(&client_for(&server), "report.csv", 12, None)
            .await
            .unwrap();
        assert_eq!(file_id, "F0123456789");

        let response = complete_upload(
            &client_for(&server),
            &CompleteUpload {
                files: &[json!({"id": file_id, "title": "report.csv"})],
                channel_id: Some("C0123456789"),
                thread_ts: None,
                initial_comment: None,
                blocks: None,
            },
        )
        .await
        .unwrap();

        let value = json!({ "channel": "general", "files": collect_files(&response) });
        for format in [OutputFormat::Json, OutputFormat::Table, OutputFormat::Yaml] {
            let mut buf = Vec::new();
            output::format_value(&value, format, &mut buf).unwrap();
            assert!(
                String::from_utf8(buf).unwrap().contains("F0123456789"),
                "{format} lost the file id"
            );
        }

        // id-only は封筒（channel + files）の直下に識別子が無いので何も出さない
        let mut buf = Vec::new();
        output::format_value(&value, OutputFormat::IdOnly, &mut buf).unwrap();
        assert!(buf.is_empty());

        let mut buf = Vec::new();
        output::format_value(&value, OutputFormat::Json, &mut buf).unwrap();
        let rendered: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(rendered["channel"], "general");
        assert_eq!(rendered["files"][0]["id"], "F0123456789");
        assert!(rendered["files"][0].get("size").is_none());
    }
}
