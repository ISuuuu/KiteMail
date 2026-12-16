use async_imap::types::NameAttribute;
use mail_parser::MessageParser;

use super::folders::renamed_folder_path;

#[tokio::test]
async fn single_delete_checks_tagged_replies_and_sends_only_target_uid() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    for (store_ok, expunge_ok) in [(false, false), (true, false), (true, true)] {
        let (client, server) = tokio::io::duplex(2048);
        let server_task = tokio::spawn(async move {
            let mut io = BufReader::new(server);
            let mut expected = vec![
                ("LOGIN", true),
                ("UID STORE 42 +FLAGS.SILENT (\\Deleted)", store_ok),
            ];
            if store_ok {
                expected.push(("UID EXPUNGE 42", expunge_ok));
            }
            for (command, ok) in expected {
                let mut line = String::new();
                io.read_line(&mut line).await.unwrap();
                let (tag, received) = line.trim_end().split_once(' ').unwrap();
                if command == "LOGIN" {
                    assert!(received.starts_with("LOGIN "));
                } else {
                    assert_eq!(received, command);
                }
                let status = if ok { "OK" } else { "NO" };
                io.get_mut()
                    .write_all(format!("{tag} {status} test\r\n").as_bytes())
                    .await
                    .unwrap();
            }
            let mut extra = String::new();
            assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
        });
        let mut session = async_imap::Client::new(client)
            .login("test", "test")
            .await
            .unwrap();
        let result = super::expunge_selected_uid(&mut session, 42).await;
        assert_eq!(result.is_ok(), store_ok && expunge_ok);
        drop(session);
        server_task.await.unwrap();
    }
}

#[test]
fn targeted_expunge_requires_explicit_capability() {
    use super::supports_targeted_expunge;
    assert!(supports_targeted_expunge(["uidplus"].into_iter()));
    assert!(supports_targeted_expunge(["IMAP4REV2"].into_iter()));
    assert!(!supports_targeted_expunge(
        ["IMAP4rev1", "MOVE"].into_iter()
    ));
}

#[test]
fn incremental_sync_preserves_initial_window_and_flag_fallback() {
    use super::{select_sync_uids, MAX_INITIAL_FETCH};
    use std::collections::HashSet;
    let live: Vec<u32> = (1..=250).collect();
    let known: HashSet<u32> = (1..=100).collect();
    assert_eq!(
        select_sync_uids(&live, 7, Some((7, &known)), true),
        (101..=250).collect::<Vec<_>>()
    );
    let all: HashSet<u32> = live.iter().copied().collect();
    assert!(select_sync_uids(&live, 7, Some((7, &all)), true).is_empty());
    assert_eq!(
        select_sync_uids(&live, 7, Some((7, &all)), false),
        live[250 - MAX_INITIAL_FETCH..]
    );
    assert_eq!(
        select_sync_uids(&live, 8, Some((7, &all)), true),
        live[250 - MAX_INITIAL_FETCH..]
    );
    let mut missing = all.clone();
    missing.remove(&200);
    assert_eq!(
        select_sync_uids(&live, 7, Some((7, &missing)), true),
        vec![200]
    );
}

#[test]
fn fetched_uid_validation_allows_concurrent_expunges_and_rejects_duplicates_or_unexpected() {
    use super::validate_fetched_uids;
    assert!(validate_fetched_uids(&[1, 2], [2, 1].into_iter()).is_ok());
    assert!(validate_fetched_uids(&[1, 2], [1].into_iter()).is_ok());
    assert!(validate_fetched_uids(&[1, 2], std::iter::empty()).is_ok());
    assert!(validate_fetched_uids(&[1, 2], [1, 1].into_iter()).is_err());
    assert!(validate_fetched_uids(&[1, 2], [1, 3].into_iter()).is_err());
}

#[test]
fn large_incremental_gap_is_bounded_and_history_can_fill_it() {
    use super::{select_history_uids, select_sync_uids, MAX_INITIAL_FETCH};
    use std::collections::HashSet;
    let live: Vec<u32> = (1..=50_000).collect();
    let mut known: HashSet<u32> = (1..=100).collect();
    let first = select_sync_uids(&live, 7, Some((7, &known)), true);
    assert_eq!(first.len(), MAX_INITIAL_FETCH * 2);
    assert_eq!(&first[..3], &[101, 102, 103]);
    assert_eq!(*first.last().unwrap(), 50_000);
    known.extend(first);
    let (history, more) = select_history_uids(&live, &known, 100);
    assert!(more);
    assert_eq!(history.len(), 100);
    assert_eq!(*history.last().unwrap(), 49_900);
    for _ in 0..500 {
        let next = select_sync_uids(&live, 7, Some((7, &known)), true);
        assert!(next.len() <= MAX_INITIAL_FETCH * 2);
        if next.is_empty() {
            break;
        }
        known.extend(next);
    }
    assert_eq!(known.len(), live.len());
    known.remove(&25_000);
    assert_eq!(
        select_sync_uids(&live, 7, Some((7, &known)), true),
        vec![25_000]
    );
    assert_eq!(
        select_history_uids(&live, &known, 100),
        (vec![25_000], false)
    );
}

#[test]
fn rename_path_keeps_unchanged_nested_names_and_uses_server_delimiter() {
    assert_eq!(
        renamed_folder_path("Parent/Child", "Child", Some("/")),
        "Parent/Child"
    );
    assert_eq!(
        renamed_folder_path("Parent/Child.name", "New", Some("/")),
        "Parent/New"
    );
    assert_eq!(
        renamed_folder_path("Parent.Child", "New", Some(".")),
        "Parent.New"
    );
    assert_eq!(renamed_folder_path("Parent", "New", None), "New");
}

#[test]
fn index_text_reads_mime_tail_and_limits_size() {
    let raw = b"Subject: hello\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nfirst line\r\nunique tail keyword";
    let (index, text, _) = super::index_parts_from_mime(raw, 1024);
    assert!(index.contains("unique tail keyword"));
    assert!(text
        .as_deref()
        .is_some_and(|t| t.contains("unique tail keyword")));
    let (empty, no_text, no_html) = super::index_parts_from_mime(raw, raw.len() - 1);
    assert_eq!(empty, "");
    assert_eq!(no_text, None);
    assert_eq!(no_html, None);
}

use super::connect::*;
use super::folders::*;
use super::sync::*;

#[test]
fn build_imap_search_query_handles_ascii_and_utf8() {
    assert_eq!(
        build_imap_search_query("invoice \"2026\""),
        "OR SUBJECT \"invoice \\\"2026\\\"\" TEXT \"invoice \\\"2026\\\"\""
    );
    assert_eq!(
        build_imap_search_query("发票"),
        "CHARSET UTF-8 OR SUBJECT \"发票\" TEXT \"发票\""
    );
}

#[test]
fn xoauth2_authenticator_sends_bearer_then_empty_on_error() {
    use async_imap::Authenticator;
    let mut auth = XOAuth2 {
        user: "user@outlook.com".to_string(),
        token: "test_token_123".to_string(),
        step: 0,
    };
    assert_eq!(
        auth.process(b""),
        b"user=user@outlook.com\x01auth=Bearer test_token_123\x01\x01".to_vec()
    );
    assert_eq!(auth.process(b"{\"status\":\"400\"}"), Vec::<u8>::new());
}

#[test]
fn netease_host_detection_matches_163_126_yeah() {
    assert!(is_netease_host("imap.163.com"));
    assert!(is_netease_host("imap.126.com"));
    assert!(is_netease_host("imap.yeah.net"));
    assert!(!is_netease_host("imap.gmail.com"));
    assert!(!is_netease_host("outlook.office365.com"));
}

#[test]
fn plan_bodystructure_separates_body_inline_cid_small_and_large_attachments() {
    use async_imap::imap_proto::types::{
        BodyContentCommon, BodyContentSinglePart, BodyStructure as Bs, ContentDisposition,
        ContentEncoding, ContentType,
    };
    use std::borrow::Cow;

    fn common(
        ty: &'static str,
        subtype: &'static str,
        disp: Option<(&'static str, Vec<(&'static str, &'static str)>)>,
        params: Vec<(&'static str, &'static str)>,
    ) -> BodyContentCommon<'static> {
        BodyContentCommon {
            ty: ContentType {
                ty: Cow::Borrowed(ty),
                subtype: Cow::Borrowed(subtype),
                params: (!params.is_empty()).then(|| {
                    params
                        .into_iter()
                        .map(|(k, v)| (Cow::Borrowed(k), Cow::Borrowed(v)))
                        .collect()
                }),
            },
            disposition: disp.map(|(d, dp)| ContentDisposition {
                ty: Cow::Borrowed(d),
                params: (!dp.is_empty()).then(|| {
                    dp.into_iter()
                        .map(|(k, v)| (Cow::Borrowed(k), Cow::Borrowed(v)))
                        .collect()
                }),
            }),
            language: None,
            location: None,
        }
    }
    fn single(
        id: Option<&'static str>,
        enc: ContentEncoding<'static>,
        octets: u32,
    ) -> BodyContentSinglePart<'static> {
        BodyContentSinglePart {
            id: id.map(Cow::Borrowed),
            md5: None,
            description: None,
            transfer_encoding: enc,
            octets,
        }
    }

    let bs = Bs::Multipart {
        common: common("multipart", "mixed", None, vec![]),
        bodies: vec![
            Bs::Multipart {
                common: common("multipart", "alternative", None, vec![]),
                bodies: vec![
                    Bs::Text {
                        common: common("text", "plain", None, vec![("charset", "utf-8")]),
                        other: single(None, ContentEncoding::EightBit, 120),
                        lines: 4,
                        extension: None,
                    },
                    Bs::Text {
                        common: common("text", "html", None, vec![("charset", "utf-8")]),
                        other: single(None, ContentEncoding::QuotedPrintable, 300),
                        lines: 8,
                        extension: None,
                    },
                    Bs::Text {
                        common: common("text", "calendar", None, vec![("name", "invite.ics")]),
                        other: single(None, ContentEncoding::Base64, 800),
                        lines: 20,
                        extension: None,
                    },
                ],
                extension: None,
            },
            Bs::Basic {
                common: common("image", "png", Some(("inline", vec![])), vec![]),
                other: single(Some("<logo@cid>"), ContentEncoding::Base64, 40_000),
                extension: None,
            },
            Bs::Basic {
                common: common(
                    "application",
                    "pdf",
                    Some(("attachment", vec![("filename", "small.pdf")])),
                    vec![],
                ),
                other: single(None, ContentEncoding::Base64, 800_000),
                extension: None,
            },
            Bs::Basic {
                common: common(
                    "application",
                    "zip",
                    Some(("attachment", vec![("filename", "archive.zip")])),
                    vec![],
                ),
                other: single(None, ContentEncoding::Base64, 6_000_000),
                extension: None,
            },
        ],
        extension: None,
    };

    let plan = super::plan_bodystructure_fetch(&bs);
    assert_eq!(plan.body_parts.len(), 2);
    assert_eq!(plan.body_parts[0].section, "1.1");
    assert_eq!(plan.body_parts[1].section, "1.2");

    assert_eq!(plan.inline_cids.len(), 1);
    assert_eq!(plan.inline_cids[0].section, "2");
    assert_eq!(plan.inline_cids[0].cid, "logo@cid");

    assert_eq!(plan.attachments.len(), 3);
    assert_eq!(plan.attachments[0].filename, "invite.ics");
    assert_eq!(plan.attachments[0].section, "1.3");
    assert!(plan.attachments[0].download_now);

    assert_eq!(plan.attachments[1].filename, "small.pdf");
    assert_eq!(plan.attachments[1].section, "3");
    assert_eq!(plan.attachments[1].estimated_size, 584_616);
    assert!(plan.attachments[1].download_now);
    assert!(plan.has_deferred_attachments());

    assert_eq!(plan.attachments[2].filename, "archive.zip");
    assert_eq!(plan.attachments[2].section, "4");
    assert_eq!(plan.attachments[2].estimated_size, 4_384_614);
    assert!(!plan.attachments[2].download_now);
    assert!(!plan.is_pgp_mime);

    let pgp_signed_bs = Bs::Multipart {
        common: common(
            "multipart",
            "signed",
            None,
            vec![("protocol", "application/pgp-signature")],
        ),
        bodies: vec![
            Bs::Multipart {
                common: common("multipart", "mixed", None, vec![]),
                bodies: vec![
                    Bs::Text {
                        common: common("text", "plain", None, vec![("charset", "utf-8")]),
                        other: single(None, ContentEncoding::EightBit, 120),
                        lines: 4,
                        extension: None,
                    },
                    Bs::Basic {
                        common: common(
                            "application",
                            "zip",
                            Some(("attachment", vec![("filename", "big.zip")])),
                            vec![],
                        ),
                        other: single(None, ContentEncoding::Base64, 6_000_000),
                        extension: None,
                    },
                ],
                extension: None,
            },
            Bs::Basic {
                common: common("application", "pgp-signature", None, vec![]),
                other: single(None, ContentEncoding::SevenBit, 512),
                extension: None,
            },
        ],
        extension: None,
    };
    let pgp_signed_plan = super::plan_bodystructure_fetch(&pgp_signed_bs);
    assert!(pgp_signed_plan.is_pgp_mime);
    assert!(pgp_signed_plan.has_deferred_attachments());

    let smime_signed_bs = Bs::Multipart {
        common: common(
            "multipart",
            "signed",
            None,
            vec![("protocol", "application/pkcs7-signature")],
        ),
        bodies: vec![
            Bs::Text {
                common: common("text", "plain", None, vec![("charset", "utf-8")]),
                other: single(None, ContentEncoding::EightBit, 120),
                lines: 4,
                extension: None,
            },
            Bs::Basic {
                common: common("application", "pkcs7-signature", None, vec![]),
                other: single(None, ContentEncoding::Base64, 512),
                extension: None,
            },
        ],
        extension: None,
    };
    assert!(!super::plan_bodystructure_fetch(&smime_signed_bs).is_pgp_mime);
}

#[test]
fn rfc2231_and_rfc2183_size_are_decoded_in_bodystructure_plan() {
    use async_imap::imap_proto::types::{
        BodyContentCommon, BodyContentSinglePart, BodyStructure as Bs, ContentDisposition,
        ContentEncoding, ContentType,
    };
    use std::borrow::Cow;

    let bs_single = Bs::Basic {
        common: BodyContentCommon {
            ty: ContentType {
                ty: Cow::Borrowed("application"),
                subtype: Cow::Borrowed("pdf"),
                params: None,
            },
            disposition: Some(ContentDisposition {
                ty: Cow::Borrowed("attachment"),
                params: Some(vec![
                    (
                        Cow::Borrowed("filename*"),
                        Cow::Borrowed("utf-8''%E6%B5%8B%E8%AF%95%E6%96%87%E6%A1%A3.pdf"),
                    ),
                    (Cow::Borrowed("size"), Cow::Borrowed("3145728")),
                ]),
            }),
            language: None,
            location: None,
        },
        other: BodyContentSinglePart {
            id: None,
            md5: None,
            description: None,
            transfer_encoding: ContentEncoding::Base64,
            octets: 4_300_000,
        },
        extension: None,
    };
    let plan_single = super::plan_bodystructure_fetch(&bs_single);
    assert_eq!(plan_single.attachments.len(), 1);
    assert_eq!(plan_single.attachments[0].filename, "测试文档.pdf");
    assert_eq!(plan_single.attachments[0].estimated_size, 3_145_728);
    assert!(!plan_single.attachments[0].download_now);

    let bs_cont = Bs::Basic {
        common: BodyContentCommon {
            ty: ContentType {
                ty: Cow::Borrowed("application"),
                subtype: Cow::Borrowed("octet-stream"),
                params: Some(vec![
                    (
                        Cow::Borrowed("name*0*"),
                        Cow::Borrowed("utf-8''%E4%B8%AD%E6%96%87"),
                    ),
                    (
                        Cow::Borrowed("name*1*"),
                        Cow::Borrowed("%E9%99%84%E4%BB%B6"),
                    ),
                    (Cow::Borrowed("name*2"), Cow::Borrowed(".bin")),
                ]),
            },
            disposition: None,
            language: None,
            location: None,
        },
        other: BodyContentSinglePart {
            id: None,
            md5: None,
            description: None,
            transfer_encoding: ContentEncoding::Binary,
            octets: 512,
        },
        extension: None,
    };
    let plan_cont = super::plan_bodystructure_fetch(&bs_cont);
    assert_eq!(plan_cont.attachments[0].filename, "中文附件.bin");
    assert!(plan_cont.attachments[0].download_now);
    assert!(!plan_cont.has_deferred_attachments());
}

#[test]
fn select_fallback_attachment_matches_case_and_sanitized_names() {
    let raw = concat!(
        "Subject: Att Test\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"B1\"\r\n\r\n",
        "--B1\r\n",
        "Content-Type: text/plain\r\n\r\nhello\r\n",
        "--B1\r\n",
        "Content-Type: application/octet-stream\r\n",
        "Content-Disposition: attachment; filename=\"Report:2026?.bin\"\r\n\r\nfirst-bytes\r\n",
        "--B1\r\n",
        "Content-Type: application/pdf\r\n",
        "Content-Disposition: attachment; filename=\"Summary.PDF\"\r\n\r\nsecond-bytes\r\n",
        "--B1--\r\n"
    );
    let parsed = MessageParser::default().parse(raw.as_bytes()).unwrap();
    assert_eq!(
        super::select_fallback_attachment(&parsed, "summary.pdf").as_deref(),
        Some(b"second-bytes".as_slice())
    );
    assert_eq!(
        super::select_fallback_attachment(&parsed, "Report_2026_.bin").as_deref(),
        Some(b"first-bytes".as_slice())
    );
}

#[test]
fn decode_binary_and_text_sections_via_mail_parser() {
    use base64::Engine as _;
    let payload = b"PDF-binary-\x00\xFF-data";
    let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
    let decoded = super::decode_binary_section(b64.as_bytes(), "application/pdf", "base64");
    assert_eq!(decoded, payload);

    let text_b64 = base64::engine::general_purpose::STANDARD.encode("你好 MIME 正文".as_bytes());
    let decoded_text = super::decode_text_section(
        text_b64.as_bytes(),
        "text/plain",
        Some("utf-8"),
        "base64",
        false,
    );
    assert_eq!(decoded_text.as_deref(), Some("你好 MIME 正文"));
}

#[test]
fn decode_imap_mutf7_decodes_gmail_chinese_labels_and_passes_invalid() {
    assert_eq!(decode_imap_mutf7("&g0l6Pw-"), "草稿");
    assert_eq!(decode_imap_mutf7("&kc2JgQ-"), "重要");
    assert_eq!(decode_imap_mutf7("&XfJSoGYfaAc-"), "已加星标");
    assert_eq!(decode_imap_mutf7("&V4NXPpCuTvY-"), "垃圾邮件");
    assert_eq!(decode_imap_mutf7("&XfJSIJZkkK5O9g-"), "已删除邮件");
    assert_eq!(decode_imap_mutf7("&YkBnCZCuTvY-"), "所有邮件");
    assert_eq!(decode_imap_mutf7("R&-D"), "R&D");
    assert_eq!(decode_imap_mutf7("&2D3eQg-"), "🙂");
    assert_eq!(decode_imap_mutf7("Tom & Jerry"), "Tom & Jerry");
    assert_eq!(decode_imap_mutf7("&!!!-"), "&!!!-");
    assert_eq!(decode_imap_mutf7("&"), "&");
    assert_eq!(decode_imap_mutf7("已加星标"), "已加星标");
}

#[test]
fn resolve_imap_folders_filters_noselect_maps_special_use_and_decodes_leaves() {
    let (no_select, role) = classify_imap_attributes(&[
        NameAttribute::Extension("\\HasChildren".into()),
        NameAttribute::Extension("\\Noselect".into()),
    ]);
    assert!(no_select);
    assert_eq!(role, None);

    let entries = vec![
        RawImapFolderEntry {
            path: "INBOX".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: None,
        },
        RawImapFolderEntry {
            path: "[Gmail]".to_string(),
            delimiter: Some("/".to_string()),
            no_select: classify_imap_attributes(&[
                NameAttribute::NoSelect,
                NameAttribute::Extension("\\HasChildren".into()),
            ])
            .0,
            special_role: None,
        },
        RawImapFolderEntry {
            path: "[Gmail]/&g0l6Pw-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: classify_imap_attributes(&[NameAttribute::Drafts]).1,
        },
        RawImapFolderEntry {
            path: "[Gmail]/&XfJT0ZABkK5O9g-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: classify_imap_attributes(&[NameAttribute::Sent]).1,
        },
        RawImapFolderEntry {
            path: "[Gmail]/&XfJSIJZkkK5O9g-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: classify_imap_attributes(&[NameAttribute::Trash]).1,
        },
        RawImapFolderEntry {
            path: "[Gmail]/&V4NXPpCuTvY-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: classify_imap_attributes(&[NameAttribute::Junk]).1,
        },
        RawImapFolderEntry {
            path: "[Gmail]/&XfJSoGYfaAc-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: classify_imap_attributes(&[NameAttribute::Flagged]).1,
        },
        RawImapFolderEntry {
            path: "[Gmail]/&kc2JgQ-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: classify_imap_attributes(&[NameAttribute::Extension(
                "\\Important".into(),
            )])
            .1,
        },
        RawImapFolderEntry {
            path: "[Gmail]/&YkBnCZCuTvY-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: classify_imap_attributes(&[NameAttribute::All]).1,
        },
        // 同名顶层自定义标签不应在已有真实 \Trash 时冒充 "已删除"。
        RawImapFolderEntry {
            path: "Trash".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: None,
        },
        // 多级中文自定义目录保留完整 MUTF-7 路径，显示名取解码后叶子段。
        RawImapFolderEntry {
            path: "&XeVPXA-".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: None,
        },
        RawImapFolderEntry {
            path: "&XeVPXA-/&mHl27g-A".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: None,
        },
    ];

    let got = resolve_imap_folders(&entries);
    let pairs: Vec<(&str, &str)> = got
        .iter()
        .map(|f| (f.path.as_str(), f.name.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("INBOX", "收件箱"),
            ("[Gmail]/&g0l6Pw-", "草稿箱"),
            ("[Gmail]/&XfJT0ZABkK5O9g-", "已发送"),
            ("[Gmail]/&XfJSIJZkkK5O9g-", "已删除"),
            ("[Gmail]/&V4NXPpCuTvY-", "垃圾邮件"),
            ("[Gmail]/&XfJSoGYfaAc-", "已加星标"),
            ("[Gmail]/&kc2JgQ-", "重要"),
            ("[Gmail]/&YkBnCZCuTvY-", "所有邮件"),
            ("Trash", "Trash"),
            ("&XeVPXA-", "工作"),
            ("&XeVPXA-/&mHl27g-A", "项目A"),
        ]
    );
}

#[test]
fn resolve_imap_folders_falls_back_by_leaf_name_without_special_use() {
    let entries = vec![
        RawImapFolderEntry {
            path: "INBOX".to_string(),
            delimiter: Some(".".to_string()),
            no_select: false,
            special_role: None,
        },
        RawImapFolderEntry {
            path: "INBOX.Sent".to_string(),
            delimiter: Some(".".to_string()),
            no_select: false,
            special_role: None,
        },
        RawImapFolderEntry {
            path: "Archive".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: None,
        },
        RawImapFolderEntry {
            path: "Archive/2020/Sent".to_string(),
            delimiter: Some("/".to_string()),
            no_select: false,
            special_role: None,
        },
        RawImapFolderEntry {
            path: "Sent Messages".to_string(),
            delimiter: None,
            no_select: false,
            special_role: None,
        },
    ];

    let got = resolve_imap_folders(&entries);
    let pairs: Vec<(&str, &str)> = got
        .iter()
        .map(|f| (f.path.as_str(), f.name.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("INBOX", "收件箱"),
            ("INBOX.Sent", "已发送"),
            ("Archive", "归档"),
            ("Archive/2020/Sent", "Sent"),
            ("Sent Messages", "已发送"),
        ]
    );
}

/// 自动清空只对服务端挑出的 UID 打删除标志并 `UID EXPUNGE`，
/// 本文件夹里早被标 `\Deleted` 的无关邮件不会被顺带清掉（不是整箱 EXPUNGE）。
#[tokio::test]
async fn auto_empty_expunge_sends_only_the_given_uids() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        let mut io = BufReader::new(server);
        let mut seen: Vec<String> = Vec::new();
        // LOGIN
        let mut line = String::new();
        io.read_line(&mut line).await.unwrap();
        let (tag, _) = line.trim_end().split_once(' ').unwrap();
        io.get_mut()
            .write_all(format!("{tag} OK logged in\r\n").as_bytes())
            .await
            .unwrap();
        for _ in 0..2 {
            let mut line = String::new();
            io.read_line(&mut line).await.unwrap();
            let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
            seen.push(cmd.to_string());
            io.get_mut()
                .write_all(format!("{tag} OK done\r\n").as_bytes())
                .await
                .unwrap();
        }
        let mut extra = String::new();
        assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
        seen
    });
    let mut session = async_imap::Client::new(client)
        .login("test", "test")
        .await
        .unwrap();
    super::auto_empty_expunge_uids(&mut session, &[7, 8])
        .await
        .unwrap();
    drop(session);
    assert_eq!(
        server_task.await.unwrap(),
        vec![
            "UID STORE 7,8 +FLAGS.SILENT (\\Deleted)".to_string(),
            "UID EXPUNGE 7,8".to_string(),
        ]
    );
}

/// 空集合什么都不发：不能把整箱邮件连带清除。
#[tokio::test]
async fn auto_empty_expunge_skips_an_empty_set() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(2048);
    let server_task = tokio::spawn(async move {
        let mut io = BufReader::new(server);
        let mut line = String::new();
        io.read_line(&mut line).await.unwrap();
        let (tag, _) = line.trim_end().split_once(' ').unwrap();
        io.get_mut()
            .write_all(format!("{tag} OK logged in\r\n").as_bytes())
            .await
            .unwrap();
        let mut extra = String::new();
        assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
    });
    let mut session = async_imap::Client::new(client)
        .login("test", "test")
        .await
        .unwrap();
    super::auto_empty_expunge_uids(&mut session, &[])
        .await
        .unwrap();
    drop(session);
    server_task.await.unwrap();
}

#[test]
fn auto_empty_uid_set_is_comma_joined() {
    assert_eq!(super::uid_set(&[3, 1, 2]), "3,1,2");
}

#[tokio::test]
async fn auto_empty_aborts_when_uidvalidity_mismatch() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        let mut io = BufReader::new(server);
        // LOGIN
        let mut line = String::new();
        io.read_line(&mut line).await.unwrap();
        let (tag, _) = line.trim_end().split_once(' ').unwrap();
        io.get_mut()
            .write_all(format!("{tag} OK logged in\r\n").as_bytes())
            .await
            .unwrap();
        // SELECT Trash (returns UIDVALIDITY 99, different from expected 42)
        let mut line = String::new();
        io.read_line(&mut line).await.unwrap();
        let (tag, _) = line.trim_end().split_once(' ').unwrap();
        io.get_mut()
            .write_all(
                format!(
                    "* 2 EXISTS\r\n* OK [UIDVALIDITY 99] UIDs valid\r\n{tag} OK [READ-WRITE] SELECT completed\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        // Must NOT receive CAPABILITY / UID STORE / UID EXPUNGE.
        let mut extra = String::new();
        assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
    });
    let mut session = async_imap::Client::new(client)
        .login("test", "test")
        .await
        .unwrap();
    let (confirmed, err) =
        super::delete_uids_in_session(&mut session, "Trash", 42, &[7, 8], 10).await;
    drop(session);
    server_task.await.unwrap();
    assert!(confirmed.is_empty());
    assert!(err.is_some_and(|e| e.contains("UIDVALIDITY")));
}

#[test]
fn partial_fetch_header_fields_includes_message_id() {
    assert!(
        super::PARTIAL_FETCH_HEADER_FIELDS.contains("MESSAGE-ID"),
        "{}",
        super::PARTIAL_FETCH_HEADER_FIELDS
    );
}

#[tokio::test]
async fn delete_uids_in_session_returns_confirmed_uids_on_midway_failure() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        let mut io = BufReader::new(server);
        for step in 0..7 {
            let mut line = String::new();
            if io.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            let trimmed = line.trim_end();
            let (tag, cmd) = trimmed.split_once(' ').unwrap();
            let upper = cmd.to_ascii_uppercase();
            if upper.starts_with("LOGIN ") {
                io.get_mut()
                    .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                    .await
                    .unwrap();
            } else if upper.starts_with("SELECT ") {
                io.get_mut()
                    .write_all(
                        format!("* 3 EXISTS\r\n{tag} OK [READ-WRITE] selected\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
            } else if upper == "CAPABILITY" {
                io.get_mut()
                    .write_all(
                        format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK cap\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
            } else if upper.starts_with("UID STORE 11,12") || upper.starts_with("UID EXPUNGE 11,12")
            {
                io.get_mut()
                    .write_all(format!("{tag} OK batch1\r\n").as_bytes())
                    .await
                    .unwrap();
            } else if upper.starts_with("UID STORE 13") {
                io.get_mut()
                    .write_all(format!("{tag} NO temporary failure\r\n").as_bytes())
                    .await
                    .unwrap();
                break;
            } else {
                panic!("unexpected step {step}: {trimmed}");
            }
        }
    });

    let mut session = async_imap::Client::new(client)
        .login("test", "test")
        .await
        .unwrap();
    let (confirmed, err) =
        super::delete_uids_in_session(&mut session, "Trash", 0, &[11, 12, 13], 2).await;
    assert_eq!(confirmed, vec![11, 12]);
    assert!(err.is_some(), "中途失败应同时返回错误信息");
    drop(session);
    server_task.await.unwrap();
}

#[test]
fn decode_rfc2231_param_handles_non_ascii_param_keys_without_panic() {
    use std::borrow::Cow;
    let params = Some(vec![
        (Cow::Borrowed("附件名称*0"), Cow::Borrowed("abc")),
        (
            Cow::Borrowed("filename*0*"),
            Cow::Borrowed("utf-8''%E4%B8%AD%E6%96%87"),
        ),
        (Cow::Borrowed("filename*1*"), Cow::Borrowed(".txt")),
    ]);
    assert_eq!(
        super::decode_rfc2231_param(&params, "filename").as_deref(),
        Some("中文.txt")
    );

    let non_ascii_only = Some(vec![(
        Cow::Borrowed("文件名*0"),
        Cow::Borrowed("report.pdf"),
    )]);
    assert_eq!(
        super::decode_rfc2231_param(&non_ascii_only, "filename"),
        None
    );
}

#[tokio::test]
async fn read_imap_greeting_accepts_ok_and_rejects_bye_or_eof() {
    use tokio::io::AsyncWriteExt;

    let (client_ok, mut server_ok) = tokio::io::duplex(256);
    server_ok
        .write_all(b"* OK IMAP4rev1 ready\r\n")
        .await
        .unwrap();
    let mut c_ok = async_imap::Client::new(client_ok);
    assert!(super::read_imap_greeting(&mut c_ok).await.is_ok());

    let (client_bye, mut server_bye) = tokio::io::duplex(256);
    server_bye
        .write_all(b"* BYE server maintenance\r\n")
        .await
        .unwrap();
    let mut c_bye = async_imap::Client::new(client_bye);
    let err = super::read_imap_greeting(&mut c_bye).await.unwrap_err();
    assert!(err.contains("BYE"), "{err}");

    let (client_eof, server_eof) = tokio::io::duplex(256);
    drop(server_eof);
    let mut c_eof = async_imap::Client::new(client_eof);
    assert!(super::read_imap_greeting(&mut c_eof).await.is_err());
}

#[tokio::test]
async fn move_selected_uid_falls_back_to_copy_store_expunge_when_move_absent() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        let mut io = BufReader::new(server);
        let mut seen_cmds = Vec::new();
        loop {
            let mut line = String::new();
            if io.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            let trimmed = line.trim_end();
            let (tag, cmd) = trimmed.split_once(' ').unwrap();
            seen_cmds.push(cmd.to_string());
            let upper = cmd.to_ascii_uppercase();
            if upper.starts_with("LOGIN ") {
                io.get_mut()
                    .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                    .await
                    .unwrap();
            } else if upper == "CAPABILITY" {
                io.get_mut()
                    .write_all(
                        format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK cap\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
            } else if upper.starts_with("UID COPY 42 \"ARCHIVE BOX\"")
                || upper.starts_with("UID STORE 42 +FLAGS.SILENT (\\DELETED)")
                || upper.starts_with("UID EXPUNGE 42")
            {
                io.get_mut()
                    .write_all(format!("{tag} OK done\r\n").as_bytes())
                    .await
                    .unwrap();
            } else {
                panic!("unexpected command: {trimmed}");
            }
        }
        seen_cmds
    });

    let mut session = async_imap::Client::new(client)
        .login("test", "test")
        .await
        .unwrap();
    super::move_selected_uid(&mut session, 42, "Archive Box")
        .await
        .unwrap();
    drop(session);
    let cmds = server_task.await.unwrap();
    assert!(cmds.iter().any(|c| c == "UID COPY 42 \"Archive Box\""));
    assert!(cmds
        .iter()
        .any(|c| c == "UID STORE 42 +FLAGS.SILENT (\\Deleted)"));
    assert!(cmds.iter().any(|c| c == "UID EXPUNGE 42"));
}

#[tokio::test]
async fn verify_uid_validity_rejects_mismatch_on_select() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        let mut io = BufReader::new(server);
        for _ in 0..2 {
            let mut line = String::new();
            if io.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
            if cmd.to_ascii_uppercase().starts_with("LOGIN ") {
                io.get_mut()
                    .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                    .await
                    .unwrap();
            } else if cmd.to_ascii_uppercase().starts_with("SELECT ") {
                io.get_mut()
                    .write_all(
                        format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 88] ok\r\n{tag} OK selected\r\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        }
    });
    let mut session = async_imap::Client::new(client)
        .login("test", "test")
        .await
        .unwrap();
    let mb = session.select("INBOX").await.unwrap();
    assert_eq!(
        super::verify_uid_validity(&mb, Some(77)).unwrap_err(),
        "UIDVALIDITY_CHANGED"
    );
    assert!(super::verify_uid_validity(&mb, Some(88)).is_ok());
    assert!(super::verify_uid_validity(&mb, None).is_ok());
    assert!(super::verify_uid_validity(&mb, Some(0)).is_ok());
    drop(session);
    server_task.await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn tcp_keepalive_enables_so_keepalive_on_socket() {
    use std::os::windows::io::AsRawSocket;

    const SOL_SOCKET: i32 = 0xffff;
    const SO_KEEPALIVE: i32 = 0x0008;

    #[link(name = "ws2_32")]
    extern "system" {
        fn getsockopt(s: usize, level: i32, optname: i32, optval: *mut u8, optlen: *mut i32)
            -> i32;
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
    let client = tokio::net::TcpStream::connect(addr).await.unwrap();
    super::configure_tcp_keepalive(&client);

    let mut val: i32 = 0;
    let mut len: i32 = std::mem::size_of::<i32>() as i32;
    let rc = unsafe {
        getsockopt(
            client.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_KEEPALIVE,
            (&mut val as *mut i32).cast::<u8>(),
            &mut len,
        )
    };
    assert_eq!(rc, 0);
    assert_ne!(val, 0, "SO_KEEPALIVE should be enabled");
    let _ = accept.await.unwrap();
}

struct DuplexConnector {
    connect_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    drop_after_first_store: bool,
    supports_move: bool,
    inbox_uid_validity: u32,
    archive_uid_validity: u32,
    transcript: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
}

impl super::ImapSessionConnector for DuplexConnector {
    type Stream = tokio::io::DuplexStream;

    fn connect(
        &mut self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<async_imap::Session<Self::Stream>, String>>
                + Send
                + '_,
        >,
    > {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let attempt = self.connect_count.fetch_add(1, Ordering::SeqCst) + 1;
        let drop_first = self.drop_after_first_store && attempt == 1;
        let supports_move = self.supports_move;
        let inbox_v = self.inbox_uid_validity;
        let archive_v = self.archive_uid_validity;
        let transcript = std::sync::Arc::clone(&self.transcript);

        Box::pin(async move {
            let (client, server) = tokio::io::duplex(8192);
            tokio::spawn(async move {
                let mut io = BufReader::new(server);
                let mut cmds = Vec::new();
                let mut stores_seen = 0usize;
                loop {
                    let mut line = String::new();
                    let n = match io.read_line(&mut line).await {
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim_end();
                    let Some((tag, cmd)) = trimmed.split_once(' ') else {
                        break;
                    };
                    cmds.push(cmd.to_string());
                    let upper = cmd.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = io
                            .get_mut()
                            .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                            .await;
                    } else if upper.starts_with("SELECT ") {
                        let validity = if upper.contains("ARCHIVE") {
                            archive_v
                        } else {
                            inbox_v
                        };
                        let _ = io
                            .get_mut()
                            .write_all(
                                format!(
                                    "* 5 EXISTS\r\n* OK [UIDVALIDITY {validity}] ok\r\n{tag} OK [READ-WRITE] selected\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if upper == "CAPABILITY" {
                        let cap_line = if supports_move {
                            "* CAPABILITY IMAP4rev1 MOVE UIDPLUS"
                        } else {
                            "* CAPABILITY IMAP4rev1 UIDPLUS"
                        };
                        let _ = io
                            .get_mut()
                            .write_all(format!("{cap_line}\r\n{tag} OK cap\r\n").as_bytes())
                            .await;
                    } else if upper.starts_with("UID STORE ") {
                        stores_seen += 1;
                        if drop_first && stores_seen == 2 {
                            // 模拟第二条命令前/中对端意外断线（直接 EOF）。
                            break;
                        }
                        let _ = io
                            .get_mut()
                            .write_all(format!("{tag} OK stored\r\n").as_bytes())
                            .await;
                    } else if upper.starts_with("UID MOVE ") {
                        if upper.contains("FORBIDDEN") {
                            let _ = io
                                .get_mut()
                                .write_all(format!("{tag} NO mailbox forbidden\r\n").as_bytes())
                                .await;
                        } else {
                            let _ = io
                                .get_mut()
                                .write_all(format!("{tag} OK moved\r\n").as_bytes())
                                .await;
                        }
                    } else if upper.starts_with("UID COPY ") {
                        let _ = io
                            .get_mut()
                            .write_all(format!("{tag} OK copied\r\n").as_bytes())
                            .await;
                    } else if upper.starts_with("UID EXPUNGE ") {
                        let _ = io
                            .get_mut()
                            .write_all(format!("{tag} OK expunged\r\n").as_bytes())
                            .await;
                    } else if upper == "LOGOUT" {
                        let _ = io
                            .get_mut()
                            .write_all(format!("* BYE bye\r\n{tag} OK logout\r\n").as_bytes())
                            .await;
                        break;
                    } else {
                        let _ = io
                            .get_mut()
                            .write_all(format!("{tag} BAD unexpected\r\n").as_bytes())
                            .await;
                    }
                }
                transcript.lock().unwrap().push(cmds);
            });

            async_imap::Client::new(client)
                .login("test", "test")
                .await
                .map_err(|(e, _)| format!("mock login failed: {e}"))
        })
    }
}

#[tokio::test]
async fn managed_session_reuses_connection_and_switches_folder_on_demand() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let connect_count = Arc::new(AtomicUsize::new(0));
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let mut session = super::ManagedImapSession::new(DuplexConnector {
        connect_count: Arc::clone(&connect_count),
        drop_after_first_store: false,
        supports_move: true,
        inbox_uid_validity: 100,
        archive_uid_validity: 200,
        transcript: Arc::clone(&transcript),
    });

    assert!(!session.is_connected());
    session
        .set_flag("INBOX", 10, "\\Seen", true, Some(100))
        .await
        .unwrap();
    session
        .set_flag("INBOX", 11, "\\Flagged", true, Some(100))
        .await
        .unwrap();
    session
        .move_message("INBOX", 12, "Archive", Some(100))
        .await
        .unwrap();
    session
        .move_message("INBOX", 13, "Trash", Some(100))
        .await
        .unwrap();
    assert_eq!(session.selected_folder(), Some("INBOX"));
    assert_eq!(session.selected_uid_validity(), Some(100));

    // 切换到另一邮箱时才发送新的 SELECT；随后在该邮箱连续操作继续复用。
    session
        .set_flag("Archive", 20, "\\Seen", false, Some(200))
        .await
        .unwrap();
    session
        .set_flag("Archive", 21, "\\Seen", true, Some(200))
        .await
        .unwrap();
    assert_eq!(session.selected_folder(), Some("Archive"));
    assert_eq!(session.selected_uid_validity(), Some(200));

    session.close().await;

    assert_eq!(connect_count.load(Ordering::SeqCst), 1);
    let log = transcript.lock().unwrap();
    assert_eq!(log.len(), 1);
    let select_cmds: Vec<&String> = log[0]
        .iter()
        .filter(|c| c.to_ascii_uppercase().starts_with("SELECT "))
        .collect();
    assert_eq!(select_cmds, vec!["SELECT \"INBOX\"", "SELECT \"Archive\""]);
    let cap_cmds = log[0]
        .iter()
        .filter(|c| c.eq_ignore_ascii_case("CAPABILITY"))
        .count();
    assert_eq!(cap_cmds, 1, "CAPABILITY 应在单次连接内缓存复用");
}

#[tokio::test]
async fn managed_session_recovers_once_on_transport_drop_but_not_protocol_no() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let connect_count = Arc::new(AtomicUsize::new(0));
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let mut session = super::ManagedImapSession::new(DuplexConnector {
        connect_count: Arc::clone(&connect_count),
        drop_after_first_store: true,
        supports_move: true,
        inbox_uid_validity: 100,
        archive_uid_validity: 200,
        transcript: Arc::clone(&transcript),
    });

    // 第 1 条命令正常执行。
    session
        .set_flag("INBOX", 1, "\\Seen", true, Some(100))
        .await
        .unwrap();
    // 第 2 条命令遇到对端断开：应自动重建第 2 条连接、重选 INBOX 并完成重试。
    session
        .set_flag("INBOX", 2, "\\Seen", true, Some(100))
        .await
        .unwrap();
    assert_eq!(connect_count.load(Ordering::SeqCst), 2);

    // IMAP NO 属于协议拒绝，不应触发重建连接，且会话仍可继续后续命令。
    let err = session
        .move_message("INBOX", 3, "FORBIDDEN", Some(100))
        .await
        .unwrap_err();
    assert!(err.contains("失败"), "{err}");
    assert_eq!(connect_count.load(Ordering::SeqCst), 2);

    session
        .set_flag("INBOX", 4, "\\Flagged", true, Some(100))
        .await
        .unwrap();
    assert_eq!(connect_count.load(Ordering::SeqCst), 2);
    session.close().await;
}

#[tokio::test]
async fn managed_session_aborts_on_uidvalidity_mismatch_without_reconnect() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let connect_count = Arc::new(AtomicUsize::new(0));
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let mut session = super::ManagedImapSession::new(DuplexConnector {
        connect_count: Arc::clone(&connect_count),
        drop_after_first_store: false,
        supports_move: true,
        inbox_uid_validity: 300,
        archive_uid_validity: 400,
        transcript: Arc::clone(&transcript),
    });

    let err = session
        .move_message("INBOX", 9, "Archive", Some(100))
        .await
        .unwrap_err();
    assert_eq!(err, "UIDVALIDITY_CHANGED");
    assert_eq!(connect_count.load(Ordering::SeqCst), 1);

    // 即使已经在 INBOX 上缓存了新 UIDVALIDITY=300，传入旧 expected=100 仍必须拒绝。
    let err2 = session
        .set_flag("INBOX", 9, "\\Seen", true, Some(100))
        .await
        .unwrap_err();
    assert_eq!(err2, "UIDVALIDITY_CHANGED");
    assert_eq!(connect_count.load(Ordering::SeqCst), 1);

    session.close().await;
    let log = transcript.lock().unwrap();
    assert!(
        !log[0].iter().any(|c| c.starts_with("UID ")),
        "UIDVALIDITY 不一致时不得下发任何 UID STORE/MOVE"
    );
}

#[tokio::test]
async fn managed_session_batches_flags_moves_and_delete_fallback_on_single_connection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let connect_count = Arc::new(AtomicUsize::new(0));
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let mut session = super::ManagedImapSession::new(DuplexConnector {
        connect_count: Arc::clone(&connect_count),
        drop_after_first_store: false,
        supports_move: false,
        inbox_uid_validity: 55,
        archive_uid_validity: 66,
        transcript: Arc::clone(&transcript),
    });

    session
        .set_flags_batch("INBOX", &[0, 10, 11, 12], "\\Seen", true, Some(55))
        .await
        .unwrap();
    session
        .move_messages_batch("INBOX", &[10, 11], "Archive Box", Some(55))
        .await
        .unwrap();
    session.delete_message("INBOX", 12, Some(55)).await.unwrap();
    session.close().await;

    assert_eq!(connect_count.load(Ordering::SeqCst), 1);
    let log = transcript.lock().unwrap();
    assert_eq!(log.len(), 1);
    let cmds = &log[0];
    assert!(cmds
        .iter()
        .any(|c| c == "UID STORE 10,11,12 +FLAGS.SILENT (\\Seen)"));
    assert!(cmds.iter().any(|c| c == "UID COPY 10,11 \"Archive Box\""));
    assert!(cmds.iter().any(|c| c == "UID EXPUNGE 10,11"));
    assert!(cmds.iter().any(|c| c == "UID EXPUNGE 12"));
    assert_eq!(
        cmds.iter()
            .filter(|c| c.eq_ignore_ascii_case("CAPABILITY"))
            .count(),
        1
    );
}

#[tokio::test]
async fn managed_session_copy_expunge_reconnect_does_not_duplicate_uid_copy() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let connect_count = Arc::new(AtomicUsize::new(0));
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let mut session = super::ManagedImapSession::new(DuplexConnector {
        connect_count: Arc::clone(&connect_count),
        drop_after_first_store: true,
        supports_move: false,
        inbox_uid_validity: 55,
        archive_uid_validity: 66,
        transcript: Arc::clone(&transcript),
    });

    // 先执行一次 UID STORE（stores_seen = 1），随后的 move_message 在 UID COPY 成功后于 STORE \Deleted 阶段断线（stores_seen = 2）。
    session
        .set_flag("INBOX", 1, "\\Seen", true, Some(55))
        .await
        .unwrap();
    session
        .move_message("INBOX", 2, "Archive", Some(55))
        .await
        .unwrap();
    session.close().await;

    assert_eq!(connect_count.load(Ordering::SeqCst), 2);
    let log = transcript.lock().unwrap();
    assert_eq!(log.len(), 2);
    let copy_count: usize = log
        .iter()
        .flatten()
        .filter(|c| c.starts_with("UID COPY "))
        .count();
    assert_eq!(copy_count, 1, "EXPUNGE 阶段断线重连不得重复下发 UID COPY");
    assert!(
        !log[1].iter().any(|c| c.starts_with("UID COPY ")),
        "重连会话只应补发 STORE \\Deleted 与 UID EXPUNGE: {:?}",
        log[1]
    );
    assert!(log[1]
        .iter()
        .any(|c| c == "UID STORE 2 +FLAGS.SILENT (\\Deleted)"));
    assert!(log[1].iter().any(|c| c == "UID EXPUNGE 2"));
}

#[test]
fn index_batch_skips_pgp_protected_messages_and_extracts_fallback_from() {
    let plain = b"From: alice@example.com\r\nContent-Type: text/plain\r\n\r\nHello world";
    let (uid, idx, full) = super::index_batch_entry_from_bytes(10, plain, 262_144, &[]);
    assert_eq!(uid, 10);
    assert_eq!(idx, "Hello world");
    assert!(full.is_some());

    let pgp_mime = concat!(
        "From: alice@example.com\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"bnd\"\r\n\r\n",
        "--bnd\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n",
        "--bnd\r\nContent-Type: application/octet-stream\r\n\r\n-----BEGIN PGP MESSAGE-----\r\ncipher\r\n-----END PGP MESSAGE-----\r\n",
        "--bnd--\r\n"
    );
    let (uid_pgp, idx_pgp, full_pgp) =
        super::index_batch_entry_from_bytes(11, pgp_mime.as_bytes(), 262_144, &[]);
    assert_eq!(uid_pgp, 11);
    assert!(idx_pgp.is_empty());
    assert!(full_pgp.is_none());

    let inline_pgp = concat!(
        "From: alice@example.com\r\n",
        "Content-Type: text/plain\r\n\r\n",
        "-----BEGIN PGP MESSAGE-----\r\ncipher\r\n-----END PGP MESSAGE-----\r\n"
    );
    let (_, idx_inline, full_inline) =
        super::index_batch_entry_from_bytes(12, inline_pgp.as_bytes(), 262_144, &[]);
    assert!(idx_inline.is_empty());
    assert!(full_inline.is_none());

    let meta =
        super::parse_header_metadata(b"From: Alice <alice@example.com>\r\nSubject: Hi\r\n", &[]);
    assert_eq!(meta.fallback_from.as_deref(), Some("alice@example.com"));
}

#[test]
fn parse_quota_response_handles_standard_empty_and_malformed() {
    assert_eq!(
        super::parse_quota_response("* QUOTA \"\" (STORAGE 1024 10240)"),
        Some((1024 * 1024, 10240 * 1024))
    );
    assert_eq!(
        super::parse_quota_response(
            "* QUOTAROOT \"INBOX\" \"\"\r\n* QUOTA \"INBOX\" (MESSAGE 12 1000 storage 512 2048)\r\n"
        ),
        Some((512 * 1024, 2048 * 1024))
    );
    assert_eq!(super::parse_quota_response("* QUOTA \"\" ()"), None);
    assert_eq!(
        super::parse_quota_response("* QUOTA \"\" (MESSAGE 10 500)"),
        None
    );
    assert_eq!(
        super::parse_quota_response("BAD command not supported"),
        None
    );
    assert_eq!(
        super::parse_quota_response("* QUOTA \"\" (STORAGE abc 10240)"),
        None
    );
}
