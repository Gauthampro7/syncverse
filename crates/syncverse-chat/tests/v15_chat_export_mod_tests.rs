//! Integration tests for Syncverse v1.5.0 chat transcript/bookmark export and moderation slash commands.

use std::collections::HashMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_chat::{
    export_bookmarks_markdown, export_chat_records, export_chat_to_path, format_help,
    format_media_timecode, parse_moderation_or_export_command, ChatExportFormat, ChatRecord,
    ModerationOrExportCommand, FLAG_TOMBSTONE, UNANCHORED_MEDIA_PTS,
};

fn unique_temp_path(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("syncverse_v15_chat_{}_{}_{}", std::process::id(), nanos, name))
}

#[test]
fn chat_export_format_parse_extension_and_default() {
    assert_eq!(ChatExportFormat::default(), ChatExportFormat::Markdown);

    assert_eq!(ChatExportFormat::parse("md"), Some(ChatExportFormat::Markdown));
    assert_eq!(ChatExportFormat::parse("MARKDOWN"), Some(ChatExportFormat::Markdown));
    assert_eq!(ChatExportFormat::parse("txt"), Some(ChatExportFormat::PlainText));
    assert_eq!(ChatExportFormat::parse("Text"), Some(ChatExportFormat::PlainText));
    assert_eq!(ChatExportFormat::parse("jsonl"), Some(ChatExportFormat::JsonLines));
    assert_eq!(ChatExportFormat::parse("JSON"), Some(ChatExportFormat::JsonLines));
    assert_eq!(ChatExportFormat::parse("bookmarks"), Some(ChatExportFormat::BookmarksCueSheet));
    assert_eq!(ChatExportFormat::parse("cue"), Some(ChatExportFormat::BookmarksCueSheet));
    assert_eq!(ChatExportFormat::parse("xml"), None);

    assert_eq!(ChatExportFormat::Markdown.extension(), "md");
    assert_eq!(ChatExportFormat::PlainText.extension(), "txt");
    assert_eq!(ChatExportFormat::JsonLines.extension(), "jsonl");
    assert_eq!(ChatExportFormat::BookmarksCueSheet.extension(), "md");
}

#[test]
fn format_media_timecode_handles_standard_and_unanchored() {
    assert_eq!(format_media_timecode(0), "00:00:00");
    assert_eq!(format_media_timecode(59_999), "00:00:59");
    assert_eq!(format_media_timecode(3_723_450), "01:02:03");
    assert_eq!(format_media_timecode(360_000_000), "100:00:00");
    assert_eq!(format_media_timecode(UNANCHORED_MEDIA_PTS), "--:--:--");
}

#[test]
fn export_markdown_escapes_special_chars_and_skips_tombstones() {
    let alice = [1u8; 16];
    let bob = [2u8; 16];
    let mut deleted = ChatRecord::new_text(1002, 30_000, bob, "Bob".into(), "secret deleted");
    deleted.flags |= FLAG_TOMBSTONE;

    let records = vec![
        ChatRecord::new_text(1000, 65_000, alice, "Al|ice".into(), "a|b *bold* _it_ `code`\nline2"),
        deleted,
        ChatRecord::new_text(1003, UNANCHORED_MEDIA_PTS, bob, "Bob".into(), "<tag>"),
    ];

    let mut names = HashMap::new();
    names.insert(alice, "Alice|Host".to_string());

    let md = export_chat_records(&records, ChatExportFormat::Markdown, Some("Movie Night"), |id| {
        names.get(&id).cloned().unwrap_or_default()
    });

    assert!(md.starts_with("# Movie Night\n\n| Time | Sender | Message |\n| --- | --- | --- |\n"));
    assert!(md.contains("| [00:01:05] | Alice\\|Host | a\\|b \\*bold\\* \\_it\\_ \\`code\\` line2 |"));
    assert!(md.contains("| [--:--:--] | Bob | &lt;tag&gt; |"));
    assert!(!md.contains("secret deleted"));
}

#[test]
fn export_plaintext_formats_lines_and_resolves_sender() {
    let alice = [0xAA; 16];
    let bob = [0xBB; 16];
    let records = vec![
        ChatRecord::new_text(1000, 12_000, alice, "old".into(), "First!"),
        ChatRecord::new_text(1001, 75_000, bob, "Bob".into(), "Second!"),
    ];

    let txt = export_chat_records(&records, ChatExportFormat::PlainText, Some("Lobby"), |id| {
        if id == alice {
            "Alice".to_string()
        } else {
            String::new()
        }
    });

    assert_eq!(
        txt,
        "# Lobby\n[00:00:12] Alice: First!\n[00:01:15] Bob: Second!\n"
    );
}

#[test]
fn export_jsonlines_escapes_rfc8259_control_chars_cjk_and_emoji() {
    let alice = [0x01; 16];
    let mut tomb = ChatRecord::new_text(1005, 5000, alice, "Alice".into(), "hidden");
    tomb.flags |= FLAG_TOMBSTONE;

    let records = vec![
        ChatRecord::new_text(
            2000,
            125_000,
            alice,
            "Alice\"\\".into(),
            "Hi \"world\" \\ \n\r\t\x00\x08\x0c\x1f 日本語 🎬",
        ),
        ChatRecord::new_text(2001, UNANCHORED_MEDIA_PTS, alice, "Alice".into(), "lobby"),
        tomb,
    ];

    let jsonl = export_chat_records(&records, ChatExportFormat::JsonLines, None, |_| String::new());
    let lines: Vec<&str> = jsonl.lines().collect();
    assert_eq!(lines.len(), 2);

    assert!(lines[0].starts_with('{') && lines[0].ends_with('}'));
    assert!(lines[0].contains("\"sender\":\"Alice\\\"\\\\\""));
    assert!(lines[0].contains("\"media_timestamp_ms\":125000"));
    assert!(lines[0].contains("\"media_timecode\":\"00:02:05\""));
    assert!(lines[0].contains(
        "\"text\":\"Hi \\\"world\\\" \\\\ \\n\\r\\t\\u0000\\b\\f\\u001f 日本語 🎬\""
    ));

    assert!(lines[1].contains("\"media_timestamp_ms\":null"));
    assert!(lines[1].contains("\"media_timecode\":\"unanchored\""));
    assert!(!jsonl.contains("hidden"));
}

#[test]
fn export_bookmarks_cue_sheet_sorts_chronologically_and_strips_media_hash() {
    let sid = [7u8; 16];
    let mut deleted_bm = ChatRecord::new_bookmark(1000, 10_000, sid, "Alice".into(), Some("Deleted"));
    deleted_bm.flags |= FLAG_TOMBSTONE;

    let records = vec![
        ChatRecord::new_text(1001, 5_000, sid, "Alice".into(), "not a bookmark"),
        ChatRecord::new_bookmark_for_media(
            1002,
            180_000,
            sid,
            "Alice".into(),
            Some("Climax"),
            [0x42; 32],
        ),
        ChatRecord::new_bookmark(1003, 30_000, sid, "Bob".into(), Some("Opening")),
        ChatRecord::new_bookmark(1004, 90_000, sid, "Bob".into(), None),
        deleted_bm,
    ];

    let cue = export_bookmarks_markdown(&records, "Blade Runner");
    assert_eq!(
        cue,
        "# Bookmarks: Blade Runner\n\n\
         - [00:00:30] - Opening\n\
         - [00:01:30] - Bookmark\n\
         - [00:03:00] - Climax\n"
    );

    let via_enum = export_chat_records(
        &records,
        ChatExportFormat::BookmarksCueSheet,
        Some("Blade Runner"),
        |_| String::new(),
    );
    assert_eq!(via_enum, cue);

    let empty = export_bookmarks_markdown(&[], "Empty Movie");
    assert!(empty.contains("# Bookmarks: Empty Movie"));
    assert!(empty.contains("_No bookmarks recorded._"));
}

#[test]
fn export_chat_to_path_writes_file_and_returns_exact_count() {
    let sid = [9u8; 16];
    let mut deleted = ChatRecord::new_text(1001, 2000, sid, "Alice".into(), "gone");
    deleted.flags |= FLAG_TOMBSTONE;

    let records = vec![
        ChatRecord::new_text(1000, 1000, sid, "Alice".into(), "Hello"),
        ChatRecord::new_bookmark(1002, 5000, sid, "Bob".into(), Some("Intro")),
        deleted,
    ];

    let tx_path = unique_temp_path("transcript.txt");
    let count = export_chat_to_path(
        &tx_path,
        &records,
        ChatExportFormat::PlainText,
        Some("Room A"),
        |_| String::new(),
    )
    .expect("export transcript");
    assert_eq!(count, 2);
    let body = fs::read_to_string(&tx_path).unwrap();
    assert!(body.contains("[00:00:01] Alice: Hello"));
    assert!(body.contains("[00:00:05] Bob: Intro"));
    let _ = fs::remove_file(&tx_path);

    let bm_path = unique_temp_path("bookmarks.md");
    let bm_count = export_chat_to_path(
        &bm_path,
        &records,
        ChatExportFormat::BookmarksCueSheet,
        Some("Room A"),
        |_| String::new(),
    )
    .expect("export bookmarks");
    assert_eq!(bm_count, 1);
    let bm_body = fs::read_to_string(&bm_path).unwrap();
    assert!(bm_body.contains("- [00:00:05] - Intro"));
    let _ = fs::remove_file(&bm_path);
}

#[test]
fn parse_moderation_and_export_chat_commands() {
    // Non-matching commands
    assert_eq!(parse_moderation_or_export_command("hello world"), None);
    assert_eq!(parse_moderation_or_export_command("/seek 1:00"), None);
    assert_eq!(parse_moderation_or_export_command("/export md"), None);

    // /kick
    assert_eq!(
        parse_moderation_or_export_command("/kick Alice"),
        Some(Ok(ModerationOrExportCommand::Kick {
            target: "Alice".into(),
            reason: None,
        }))
    );
    assert_eq!(
        parse_moderation_or_export_command("/KICK \"Bob Smith\" spamming links"),
        Some(Ok(ModerationOrExportCommand::Kick {
            target: "Bob Smith".into(),
            reason: Some("spamming links".into()),
        }))
    );
    assert!(matches!(parse_moderation_or_export_command("/kick"), Some(Err(_))));
    assert!(matches!(parse_moderation_or_export_command("/kick \"\""), Some(Err(_))));
    assert!(matches!(parse_moderation_or_export_command("/kick \"Alice"), Some(Err(_))));

    // /ban
    assert_eq!(
        parse_moderation_or_export_command("/ban Mallory spoilers"),
        Some(Ok(ModerationOrExportCommand::Ban {
            target: "Mallory".into(),
            reason: Some("spoilers".into()),
        }))
    );
    assert!(matches!(parse_moderation_or_export_command("/ban   "), Some(Err(_))));

    // /unban
    assert_eq!(
        parse_moderation_or_export_command("/unban \"Mallory\""),
        Some(Ok(ModerationOrExportCommand::Unban {
            target: "Mallory".into(),
        }))
    );
    assert!(matches!(parse_moderation_or_export_command("/unban"), Some(Err(_))));

    // /lock and /unlock
    assert_eq!(
        parse_moderation_or_export_command("/lock"),
        Some(Ok(ModerationOrExportCommand::RoomLock { locked: true }))
    );
    assert_eq!(
        parse_moderation_or_export_command("/UNLOCK"),
        Some(Ok(ModerationOrExportCommand::RoomLock { locked: false }))
    );

    // /export-chat
    assert_eq!(
        parse_moderation_or_export_command("/export-chat"),
        Some(Ok(ModerationOrExportCommand::ExportChat {
            format: ChatExportFormat::Markdown,
        }))
    );
    assert_eq!(
        parse_moderation_or_export_command("/export-chat txt"),
        Some(Ok(ModerationOrExportCommand::ExportChat {
            format: ChatExportFormat::PlainText,
        }))
    );
    assert_eq!(
        parse_moderation_or_export_command("/export-chat jsonl"),
        Some(Ok(ModerationOrExportCommand::ExportChat {
            format: ChatExportFormat::JsonLines,
        }))
    );
    assert_eq!(
        parse_moderation_or_export_command("/export-chat bookmarks"),
        Some(Ok(ModerationOrExportCommand::ExportChat {
            format: ChatExportFormat::BookmarksCueSheet,
        }))
    );
    assert!(matches!(
        parse_moderation_or_export_command("/export-chat yaml"),
        Some(Err(_))
    ));

    // Help entries
    assert!(format_help(Some("kick")).contains("/kick"));
    assert!(format_help(Some("ban")).contains("/ban"));
    assert!(format_help(Some("unban")).contains("/unban"));
    assert!(format_help(Some("lock")).contains("/lock"));
    assert!(format_help(Some("unlock")).contains("/unlock"));
    assert!(format_help(Some("export-chat")).contains("/export-chat"));
}
