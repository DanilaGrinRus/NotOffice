#[test]
fn full_preview_keeps_last_cyrillic_and_wide_glyphs_visible_at_all_view_zooms() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("wide.docx");
    for (word, table) in [
        ("ЁЖИК", false),
        ("ШЩЖМ", false),
        ("WWMM", false),
        ("ЁЖИК", true),
        ("ШЩЖМ", true),
        ("WWMM", true),
    ] {
        let paragraph = format!("<w:p><w:r><w:t>{word}</w:t></w:r></w:p>");
        let body = if table {
            format!("<w:tbl><w:tr><w:tc>{paragraph}</w:tc></w:tr></w:tbl>")
        } else {
            paragraph
        };
        let xml = format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
        );
        write_docx_xml_fixture(&source, &xml);
        for zoom in [0.5, 1.0, 1.25, 2.0, 4.0] {
            let ctx = egui::Context::default();
            install_windows_fonts(&ctx);
            let mut app = NotOfficeApp {
                zoom,
                fonts_initialized: true,
                ..Default::default()
            };
            app.request_open_path(source.clone());
            let original = app.docx.as_ref().unwrap().model.clone();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(4000.0, 4000.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| app.show(ctx));
            assert_preview_word_ink_is_not_clipped(&output, word);
            assert_eq!(app.docx.as_ref().unwrap().model, original);
            assert!(!app.is_dirty());
        }
    }
}

#[test]
fn full_ui_accepts_first_typed_text_after_open_without_pointer_or_tab() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("typing.docx");
    write_docx_fixture(&source, "Original");
    let source_bytes = std::fs::read(&source).unwrap();
    for type_in_first_frame in [true, false] {
        let ctx = egui::Context::default();
        let mut app = NotOfficeApp::default();
        app.request_open_path(source.clone());
        if !type_in_first_frame {
            let _ = ctx.run(egui::RawInput::default(), |ctx| app.show(ctx));
            assert!(!app.is_dirty(), "focus alone must not edit");
        }
        let input = egui::RawInput {
            events: vec![egui::Event::Text("Новый ".into())],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.show(ctx));
        assert_eq!(
            loaded_docx_text(&app),
            "Новый Original",
            "typing after open must not need a click"
        );
        assert_eq!(app.undo_stack.len(), 1);
    }
    assert_eq!(std::fs::read(source).unwrap(), source_bytes);
}

#[test]
fn full_ui_new_docx_focus_does_not_deliver_typing_to_previous_find_field() {
    let folder = tempfile::tempdir().unwrap();
    let first = folder.path().join("first.docx");
    let second = folder.path().join("second.docx");
    write_docx_fixture(&first, "Original");
    write_docx_fixture(&second, "Second");
    let mut app = NotOfficeApp::default();
    let ctx = egui::Context::default();
    app.request_open_path(first);
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.show(ctx));
    let first_id = ctx.memory(|memory| memory.focused()).unwrap();
    let command = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let _ = ctx.run(search_key(egui::Key::F, command), |ctx| app.show(ctx));
    assert_eq!(ctx.memory(|memory| memory.focused()), app.search_input_id);
    app.search_query = "Original".into();
    let generation = app.docx_editor_generation;
    app.request_open_path(second);
    assert_ne!(app.docx_editor_generation, generation);
    let input = egui::RawInput {
        events: vec![egui::Event::Text("X".into())],
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| app.show(ctx));
    assert_eq!(loaded_docx_text(&app), "XSecond");
    assert_eq!(
        app.search_query, "Original",
        "old toolbar field must not consume this event"
    );
    assert_ne!(ctx.memory(|memory| memory.focused()).unwrap(), first_id);
    app.undo();
    assert_eq!(loaded_docx_text(&app), "Second");
}

#[test]
fn full_ui_autofocus_is_one_shot_and_respects_find_replace_and_modal_choices() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("focus.docx");
    write_docx_fixture(&source, "Original");
    let ctx = egui::Context::default();
    let mut app = NotOfficeApp::default();
    app.request_open_path(source);
    app.pending_action = Some(PendingAction::Close);
    let _ = ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Text("Ignored".into())],
            ..Default::default()
        },
        |ctx| app.show(ctx),
    );
    assert!(app.docx_focus_pending);
    assert_eq!(loaded_docx_text(&app), "Original");
    app.cancel_pending_action();
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.show(ctx));
    assert!(!app.docx_focus_pending);
    let command = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let _ = ctx.run(search_key(egui::Key::H, command), |ctx| app.show(ctx));
    let _ = ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Text("FindText".into())],
            ..Default::default()
        },
        |ctx| app.show(ctx),
    );
    assert_eq!(app.search_query, "FindText");
    assert_eq!(loaded_docx_text(&app), "Original");
    let replacement_id = app.replacement_input_id.unwrap();
    ctx.memory_mut(|memory| memory.request_focus(replacement_id));
    let _ = ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Text("ReplaceText".into())],
            ..Default::default()
        },
        |ctx| app.show(ctx),
    );
    assert_eq!(app.replacement_text, "ReplaceText");
    assert_eq!(loaded_docx_text(&app), "Original");
    assert!(!app.is_dirty());
}

#[test]
fn full_ui_independent_windows_type_without_a_click_and_do_not_share_editor_state() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("shared.docx");
    write_docx_fixture(&source, "Original");
    let mut first = NotOfficeApp::default();
    let mut second = NotOfficeApp::default();
    let first_ctx = egui::Context::default();
    let second_ctx = egui::Context::default();
    first.request_open_path(source.clone());
    second.request_open_path(source);
    let _ = first_ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Text("A".into())],
            ..Default::default()
        },
        |ctx| first.show(ctx),
    );
    let _ = second_ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Text("B".into())],
            ..Default::default()
        },
        |ctx| second.show(ctx),
    );
    assert_eq!(loaded_docx_text(&first), "AOriginal");
    assert_eq!(loaded_docx_text(&second), "BOriginal");
    first.undo();
    assert_eq!(loaded_docx_text(&first), "Original");
    assert_eq!(loaded_docx_text(&second), "BOriginal");
}

#[test]
fn native_sized_window_keeps_initial_editor_visible_focused_and_typable_after_idle_frames() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("replace.docx");
    write_docx_xml_fixture(
        &source,
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>кот</w:t></w:r><w:r><w:t> кот</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>ЁЖИК</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#,
    );
    let ctx = egui::Context::default();
    install_windows_fonts(&ctx);
    let mut app = NotOfficeApp {
        zoom: 2.0,
        fonts_initialized: true,
        ..Default::default()
    };
    let input = |frame: usize| egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        time: Some(frame as f64 / 60.0),
        ..Default::default()
    };
    let _ = ctx.run(input(0), |ctx| app.show(ctx));
    app.request_open_path(source);
    let editor_id = docx_editor_id(app.docx_editor_generation, 0);
    for frame in 1..=60 {
        let output = ctx.run(input(frame), |ctx| app.show(ctx));
        if frame == 60 {
            assert_preview_word_ink_is_not_clipped(&output, "кот кот");
            assert_eq!(
                ctx.memory(|memory| memory.focused()),
                Some(editor_id),
                "native-sized view must retain editor focus"
            );
        }
    }
    let mut typing = input(61);
    typing.events = vec![egui::Event::Text("ТЕСТ7".into())];
    let _ = ctx.run(typing, |ctx| app.show(ctx));
    assert!(loaded_docx_text(&app).contains("ТЕСТ7"));
}

#[test]
fn initial_caret_and_text_stay_on_screen_in_a_short_window_at_four_hundred_percent() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("large-zoom.docx");
    write_docx_fixture(&source, "Visible");
    let ctx = egui::Context::default();
    let mut app = NotOfficeApp {
        zoom: 4.0,
        print_settings: print::PageSettings::default(),
        ..Default::default()
    };
    app.request_open_path(source);
    for frame in 0..60 {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640.0, 480.0),
                )),
                time: Some(frame as f64 / 60.0),
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        if frame == 59 {
            assert_preview_word_ink_is_not_clipped(&output, "Visible");
        }
    }
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(docx_editor_id(app.docx_editor_generation, 0))
    );
}

#[test]
fn find_tab_moves_directly_to_replace_and_shift_tab_returns_without_editing_docx() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("tab.docx");
    write_docx_fixture(&source, "Original");
    let mut app = NotOfficeApp::default();
    app.request_open_path(source);
    let ctx = egui::Context::default();
    let command = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let _ = ctx.run(search_key(egui::Key::H, command), |ctx| app.show(ctx));
    assert_eq!(ctx.memory(|m| m.focused()), app.search_input_id);
    let _ = ctx.run(search_key(egui::Key::Tab, egui::Modifiers::NONE), |ctx| {
        app.show(ctx)
    });
    assert_eq!(ctx.memory(|m| m.focused()), app.replacement_input_id);
    let _ = ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Text("Replacement".into())],
            ..Default::default()
        },
        |ctx| app.show(ctx),
    );
    assert_eq!(app.replacement_text, "Replacement");
    let _ = ctx.run(search_key(egui::Key::Tab, egui::Modifiers::SHIFT), |ctx| {
        app.show(ctx)
    });
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.show(ctx));
    assert_eq!(ctx.memory(|m| m.focused()), app.search_input_id);
    assert_eq!(loaded_docx_text(&app), "Original");
    assert!(!app.is_dirty());
}

#[test]
fn find_always_shows_replacement_input_without_inserting_a_tab() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("tab-visible.docx");
    write_docx_fixture(&source, "Original");
    let mut app = NotOfficeApp::default();
    app.request_open_path(source);
    let ctx = egui::Context::default();
    let command = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let _ = ctx.run(search_key(egui::Key::F, command), |ctx| app.show(ctx));
    assert!(app.replace_open);
    assert!(app.replacement_input_id.is_some());
    assert!(app.search_query.is_empty() && app.replacement_text.is_empty());
    assert_eq!(loaded_docx_text(&app), "Original");
    assert!(!app.is_dirty());
}

#[test]
fn delete_all_is_blocked_for_toolbar_fields_and_modal_prompts() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("guarded.docx");
    write_docx_fixture(&source, "Keep me");
    let mut app = NotOfficeApp::default();
    app.request_open_path(source);
    let ctx = egui::Context::default();
    for replacement_field in [false, true] {
        let id = egui::Id::new(("toolbar-field", replacement_field));
        if replacement_field {
            app.replacement_input_id = Some(id);
        } else {
            app.search_input_id = Some(id);
        }
        ctx.memory_mut(|m| m.request_focus(id));
        app.select_all_docx();
        let _ = ctx.run(
            search_key(egui::Key::Delete, egui::Modifiers::NONE),
            |ctx| {
                app.handle_docx_selection_shortcuts(ctx);
            },
        );
        assert_eq!(loaded_docx_text(&app), "Keep me");
        assert!(app.undo_stack.is_empty());
        ctx.memory_mut(|m| m.surrender_focus(id));
    }
    app.pending_action = Some(PendingAction::Close);
    let _ = ctx.run(
        search_key(egui::Key::Delete, egui::Modifiers::NONE),
        |ctx| app.handle_docx_selection_shortcuts(ctx),
    );
    assert_eq!(loaded_docx_text(&app), "Keep me");
    assert!(!app.is_dirty());
}

#[test]
fn failed_pdf_open_keeps_unsaved_docx_and_pdf_replacement_uses_existing_dirty_guard() {
    let folder = tempfile::tempdir().unwrap();
    let docx = folder.path().join("source.docx");
    let pdf = folder.path().join("broken.pdf");
    write_docx_fixture(&docx, "Original");
    std::fs::write(&pdf, b"%PDF-1.7\n\0broken").unwrap();
    let mut app = NotOfficeApp::default();
    app.request_open_path(docx.clone());
    edit_first_text(&mut app, "Keep my edits");
    app.request_open_path(pdf.clone());
    assert_eq!(app.pending_action, Some(PendingAction::Open(pdf)));
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |ctx| app.resume_pending_action(ctx));
    assert!(app.pdf.is_none());
    assert!(app.is_dirty());
    assert_eq!(loaded_docx_text(&app), "Keep my edits");
    assert_eq!(app.opened_path.as_deref(), Some(docx.as_path()));
    assert!(app.status.contains("загрузка PDF"));
}

#[cfg(windows)]
#[test]
fn pdf_opens_read_only_and_switching_back_to_docx_retires_the_pdf_view() {
    let folder = tempfile::tempdir().unwrap();
    let pdf = folder.path().join("test.pdf");
    let docx = folder.path().join("test.docx");
    pdf_view::write_test_pdf(&pdf);
    write_docx_fixture(&docx, "Original");
    let mut app = NotOfficeApp::default();
    app.request_open_path(pdf);
    assert!(app.pdf.is_some());
    assert!(app.has_document());
    assert!(!app.is_dirty());
    assert!(app.docx.is_none());
    assert!(app.plain_text().is_none());
    assert!(!app.save_document());
    app.print_document();
    assert!(app.print_receiver.is_none());
    assert!(app.pdf_print_open);
    assert_eq!(app.pdf_print_settings.last, 2);
    app.pdf_print_open = false;
    app.request_open_path(docx);
    assert!(app.pdf.is_none());
    assert!(app.docx.is_some());
}

#[test]
fn spreadsheet_column_names_continue_after_z() {
    assert_eq!(spreadsheet_column_name(0), "A");
    assert_eq!(spreadsheet_column_name(25), "Z");
    assert_eq!(spreadsheet_column_name(26), "AA");
}

#[test]
fn request_save_explains_blank_text_instead_of_opening_save_as_immediately() {
    let mut app = NotOfficeApp::blank_text();
    assert!(!app.request_save());
    assert!(app.save_prompt_open);
    assert!(!app.save_prompt_copy);
    assert!(app.save_prompt_reason.contains("не сохранён"));
    app.save_prompt_open = false;
}

#[test]
fn blank_txt_is_ready_for_immediate_typing_save_and_unsaved_close_guard() {
    let mut app = NotOfficeApp::blank_text();
    assert!(app.has_document());
    assert!(!app.is_dirty());
    assert!(app.window_title().contains("Untitled.txt"));
    let ctx = egui::Context::default();
    let input = |events| egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        events,
        ..Default::default()
    };
    let _ = ctx.run(
        input(vec![egui::Event::Text("Сразу без клика".into())]),
        |ctx| app.show(ctx),
    );
    assert_eq!(app.text.as_ref().unwrap().text, "Сразу без клика");
    for _ in 0..20 {
        let _ = ctx.run(input(vec![]), |ctx| app.show(ctx));
    }
    assert_eq!(ctx.memory(|m| m.focused()), app.text_input_id);
    assert!(!app.request_close());
    app.cancel_pending_action();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("typed.txt");
    assert!(app.save_document_to(path.clone()));
    assert!(!app.is_dirty());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "Сразу без клика");
}
#[test]
fn text_open_replacement_failure_and_switching_formats_preserve_active_data() {
    let folder = tempfile::tempdir().unwrap();
    let md = folder.path().join("note.md");
    std::fs::write(&md, "# Markdown").unwrap();
    let bad = folder.path().join("bad.rtf");
    std::fs::write(&bad, b"not rtf\0").unwrap();
    let docx = folder.path().join("test.docx");
    write_docx_fixture(&docx, "Original");
    let mut app = NotOfficeApp::blank_text();
    app.request_open_path(md.clone());
    assert_eq!(app.plain_text().as_deref(), Some("# Markdown"));
    app.request_open_path(bad);
    assert_eq!(app.plain_text().as_deref(), Some("# Markdown"));
    app.request_open_path(docx);
    assert!(app.text.is_none());
    assert!(app.docx.is_some());
    app.request_open_path(md);
    assert!(app.docx.is_none());
    assert!(app.text.is_some());
}

#[test]
fn text_recovery_restore_save_copy_and_cleanup_cover_untitled_txt_md_and_rtf() {
    use liteoffice::text_document::{TextDocument, TextKind};
    for kind in [
        None,
        Some(TextKind::Txt),
        Some(TextKind::Markdown),
        Some(TextKind::Rtf),
    ] {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("recovery");
        let source = kind.map(|kind| folder.path().join(format!("original.{}", kind.extension())));
        if let Some(source) = &source {
            std::fs::write(
                source,
                if kind == Some(TextKind::Rtf) {
                    "{\\rtf1 Original}"
                } else {
                    "Original"
                },
            )
            .unwrap();
        }
        let before = source.as_ref().map(|p| std::fs::read(p).unwrap());
        let mut app = NotOfficeApp::blank_text();
        if let Some(source) = &source {
            app.request_open_path(source.clone());
        }
        app.initialize_recovery(root.clone());
        app.text.as_mut().unwrap().text = "Несохранённое 🙂".into();
        app.sync_recovery(true);
        assert!(app.recovery_session.as_ref().unwrap().is_text());
        assert!(liteoffice::recovery::discover(&root).unwrap().0.is_empty());
        drop(app);
        let mut restored = NotOfficeApp::blank_text();
        restored.initialize_recovery(root.clone());
        assert_eq!(restored.recovery_candidates.len(), 1);
        assert!(restored.restore_first_recovery());
        assert_eq!(restored.text.as_ref().unwrap().text, "Несохранённое 🙂");
        assert_eq!(
            restored.text.as_ref().unwrap().kind,
            kind.unwrap_or(TextKind::Txt)
        );
        assert!(restored.is_dirty());
        assert!(restored.recovered_document);
        let ctx = egui::Context::default();
        for _ in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ctx| restored.show(ctx),
            );
        }
        assert_eq!(ctx.memory(|m| m.focused()), restored.text_input_id);
        assert!(!restored.request_close());
        restored.cancel_pending_action();
        assert!(!restored.save_document_to(root.join("bad.txt")));
        assert!(restored
            .recovery_session
            .as_ref()
            .unwrap()
            .restore_text()
            .is_ok());
        if let Some(source) = &source {
            assert!(!restored.save_document_to(source.clone()));
        }
        let copy = folder.path().join(format!(
            "restored.{}",
            kind.unwrap_or(TextKind::Txt).extension()
        ));
        assert!(restored.save_document_to(copy.clone()));
        assert!(!restored.is_dirty());
        assert!(!restored.recovered_document);
        assert!(restored.recovery_session.is_none());
        assert!(liteoffice::recovery::discover(&root).unwrap().0.is_empty());
        assert_eq!(TextDocument::open(&copy).unwrap().text, "Несохранённое 🙂");
        if let Some(source) = source {
            assert_eq!(std::fs::read(source).unwrap(), before.unwrap());
        }
    }
}

#[test]
fn text_recovery_error_pending_empty_edits_and_dont_save_close_keep_correct_state() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("recovery");
    let mut app = NotOfficeApp::blank_text();
    app.initialize_recovery(root.clone());
    app.text.as_mut().unwrap().text = "First".into();
    app.sync_recovery(true);
    app.text.as_mut().unwrap().text = "Latest".into();
    app.sync_recovery(false);
    assert!(app.recovery_notice.starts_with("Ожидание восстановления"));
    assert_eq!(
        app.recovery_session
            .as_ref()
            .unwrap()
            .restore_text()
            .unwrap()
            .0
            .text,
        "First"
    );
    let session = app.recovery_session.as_ref().unwrap();
    let blocked = session.directory().join("pending-00000000000000000002.tmp");
    std::fs::create_dir(&blocked).unwrap();
    app.sync_recovery(true);
    assert!(app.recovery_notice.starts_with("ОШИБКА записи"));
    assert_eq!(app.text.as_ref().unwrap().text, "Latest");
    assert_eq!(
        app.recovery_session
            .as_ref()
            .unwrap()
            .restore_text()
            .unwrap()
            .0
            .text,
        "First"
    );
    std::fs::remove_dir(blocked).unwrap();
    app.text.as_mut().unwrap().text.clear();
    app.sync_recovery(true);
    assert_eq!(
        app.recovery_session
            .as_ref()
            .unwrap()
            .restore_text()
            .unwrap()
            .0
            .text,
        ""
    );
    drop(app);
    let mut restarted = NotOfficeApp::blank_text();
    restarted.initialize_recovery(root.clone());
    assert!(restarted.restore_first_recovery());
    assert!(restarted.is_dirty());
    assert_eq!(restarted.text.as_ref().unwrap().text, "");
    assert!(!restarted.request_close());
    restarted.cancel_pending_action();
    assert!(restarted.recovery_session.is_some());
    assert!(!restarted.request_close());
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |ctx| {
        restarted.resume_pending_action(ctx)
    });
    assert!(restarted.close_approved);
    assert!(restarted.recovery_session.is_none());
    assert!(liteoffice::recovery::discover(&root).unwrap().0.is_empty());
}

#[test]
fn clean_text_close_after_undo_does_not_offer_a_stale_checkpoint() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("recovery");
    let mut app = NotOfficeApp::blank_text();
    app.initialize_recovery(root.clone());
    app.text.as_mut().unwrap().text = "Undo this edit".into();
    app.sync_recovery(true);
    app.text.as_mut().unwrap().text.clear();
    assert!(!app.is_dirty());
    assert!(app.request_close());
    drop(app);
    assert!(liteoffice::recovery::discover(&root).unwrap().0.is_empty());
}

#[test]
fn workbook_crash_recovery_restores_edited_cells_and_requires_copy() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("book.xlsx");
    std::fs::write(&source, b"protected original").unwrap();
    let root = folder.path().join("recovery");
    let mut app = NotOfficeApp {
        opened_path: Some(source.clone()),
        spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
            liteoffice::xlsx::SpreadsheetModel {
                sheet_name: "Data".into(),
                cells: vec![liteoffice::xlsx::SpreadsheetCell {
                    row: 0,
                    column: 0,
                    value: "before".into(),
                }],
                row_count: 1,
                column_count: 1,
            },
        ])),
        ..Default::default()
    };
    app.edit_workbook_copy();
    app.initialize_recovery(root.clone());
    app.spreadsheet.as_mut().unwrap().sheets[0].cells[0].value = "recovered value".into();
    app.sync_recovery(true);
    assert!(app.recovery_session.as_ref().unwrap().is_workbook());
    drop(app);

    let mut restored = NotOfficeApp::default();
    restored.initialize_recovery(root);
    assert_eq!(restored.recovery_candidates.len(), 1);
    assert!(restored.restore_first_recovery());
    assert!(restored.recovered_document);
    assert_eq!(
        restored.spreadsheet.as_ref().unwrap().sheets[0].cells[0].value,
        "recovered value"
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"protected original");

    let copy = folder.path().join("restored.xlsx");
    assert!(restored.save_workbook_to(copy.clone()));
    assert!(!restored.is_dirty());
    assert_eq!(
        liteoffice::xlsx::XlsxPackage::open(&copy).unwrap().sheets[0].cells[0].value,
        "recovered value"
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"protected original");
}

#[test]
fn workbook_undo_redo_restores_values_and_formatting() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("book.xlsx");
    std::fs::write(&source, b"protected original").unwrap();
    let mut app = NotOfficeApp {
        opened_path: Some(source),
        spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
            liteoffice::xlsx::SpreadsheetModel {
                sheet_name: "Data".into(),
                cells: vec![liteoffice::xlsx::SpreadsheetCell {
                    row: 0,
                    column: 0,
                    value: "before".into(),
                }],
                row_count: 1,
                column_count: 1,
            },
        ])),
        ..Default::default()
    };
    app.edit_workbook_copy();
    let before = app.workbook_snapshot();
    app.spreadsheet.as_mut().unwrap().sheets[0].cells[0].value = "after".into();
    app.spreadsheet.as_mut().unwrap().formats.insert(
        (0, 0, 0),
        CellFormat {
            size: 18,
            bold: true,
            fill: None,
        },
    );
    app.record_workbook_edit(before);
    assert_eq!(app.workbook_undo.len(), 1);
    assert!(app.can_undo());
    app.undo();
    assert_eq!(
        app.spreadsheet.as_ref().unwrap().sheets[0].cells[0].value,
        "before"
    );
    assert!(app.spreadsheet.as_ref().unwrap().formats.is_empty());
    assert!(app.can_redo());
    app.redo();
    assert_eq!(
        app.spreadsheet.as_ref().unwrap().sheets[0].cells[0].value,
        "after"
    );
    assert_eq!(
        app.spreadsheet.as_ref().unwrap().formats[&(0, 0, 0)],
        CellFormat {
            size: 18,
            bold: true,
            fill: None
        }
    );
}

#[test]
fn paste_range_is_one_undo_values_only_and_protects_read_only_source() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("paste-source.xlsx");
    let original = b"protected original";
    std::fs::write(&source, original).unwrap();
    let mut app = NotOfficeApp {
        opened_path: Some(source.clone()),
        spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
            liteoffice::xlsx::SpreadsheetModel {
                sheet_name: "Данные".into(),
                cells: vec![liteoffice::xlsx::SpreadsheetCell {
                    row: 2,
                    column: 1,
                    value: "старое".into(),
                }],
                row_count: 3,
                column_count: 2,
            },
        ])),
        ..Default::default()
    };
    app.edit_workbook_copy();
    app.spreadsheet.as_mut().unwrap().selected_cell = Some((2, 1));
    let undo_before = app.workbook_undo.len();
    let (rows, columns) = app
        .paste_range_text("A\tB\r\n=1+1\t\r\nC\t\tD\r\n")
        .unwrap();
    assert_eq!((rows, columns), (3, 3));
    assert_eq!(app.workbook_undo.len(), undo_before + 1);
    for (row, column, expected) in [
        (2, 1, "A"),
        (2, 2, "B"),
        (2, 3, ""),
        (3, 1, "=1+1"),
        (3, 2, ""),
        (3, 3, ""),
        (4, 1, "C"),
        (4, 2, ""),
        (4, 3, "D"),
    ] {
        assert_eq!(
            app.spreadsheet.as_ref().unwrap().sheets[0].cell_value(row, column),
            expected,
            "{row},{column}"
        );
    }
    assert_eq!(std::fs::read(&source).unwrap(), original);
    app.undo();
    assert_eq!(
        app.spreadsheet.as_ref().unwrap().sheets[0].cell_value(2, 1),
        "старое"
    );
    assert_eq!(
        app.spreadsheet.as_ref().unwrap().sheets[0].cell_value(3, 1),
        ""
    );

    let mut read_only = NotOfficeApp {
        spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
            liteoffice::xlsx::SpreadsheetModel::default(),
        ])),
        ..Default::default()
    };
    assert_eq!(
        read_only.paste_range_text("X\tY"),
        Err(liteoffice::range_paste::RangePasteError::ReadOnly)
    );
    assert!(read_only.workbook_undo.is_empty());
    assert_eq!(
        read_only.spreadsheet.as_ref().unwrap().sheets[0].cell_value(0, 0),
        ""
    );

    let too_many = "x\t".repeat(liteoffice::range_paste::MAX_PASTE_COLUMNS + 1);
    assert!(app.paste_range_text(&too_many).is_err());
    assert_eq!(app.workbook_undo.len(), undo_before);
}

#[test]
fn workbook_replace_all_is_one_undo_transaction() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("book.xlsx");
    std::fs::write(&source, b"protected original").unwrap();
    let mut app = NotOfficeApp {
        opened_path: Some(source),
        spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
            liteoffice::xlsx::SpreadsheetModel {
                sheet_name: "Data".into(),
                cells: vec![
                    liteoffice::xlsx::SpreadsheetCell {
                        row: 0,
                        column: 0,
                        value: "foo and foo".into(),
                    },
                    liteoffice::xlsx::SpreadsheetCell {
                        row: 1,
                        column: 0,
                        value: "FOO".into(),
                    },
                ],
                row_count: 2,
                column_count: 1,
            },
        ])),
        ..Default::default()
    };
    app.edit_workbook_copy();
    app.search_query = "foo".into();
    app.replacement_text = "bar".into();
    app.refresh_search();
    assert_eq!(app.search_results.hits.len(), 3);
    app.replace_spreadsheet(true);
    let values = |app: &NotOfficeApp| {
        app.spreadsheet.as_ref().unwrap().sheets[0]
            .cells
            .iter()
            .map(|cell| cell.value.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        values(&app),
        vec!["bar and bar".to_owned(), "bar".to_owned()]
    );
    assert_eq!(app.workbook_undo.len(), 1);
    app.undo();
    assert_eq!(
        values(&app),
        vec!["foo and foo".to_owned(), "FOO".to_owned()]
    );
    app.redo();
    assert_eq!(
        values(&app),
        vec!["bar and bar".to_owned(), "bar".to_owned()]
    );
}

#[test]
fn text_replace_all_is_one_undo_transaction() {
    let mut app = NotOfficeApp::blank_text();
    app.text.as_mut().unwrap().text = "foo and foo".into();
    app.search_query = "foo".into();
    app.replacement_text = "bar".into();
    app.refresh_search();
    assert_eq!(app.search_results.hits.len(), 2);
    app.replace_text(true);
    assert_eq!(app.text.as_ref().unwrap().text, "bar and bar");
    assert_eq!(app.text_undo.len(), 1);
    app.undo();
    assert_eq!(app.text.as_ref().unwrap().text, "foo and foo");
    app.redo();
    assert_eq!(app.text.as_ref().unwrap().text, "bar and bar");
}

#[cfg(windows)]
#[test]
fn docx_pdf_export_writes_a_valid_pdf() {
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("print-regression.docx");
    write_print_fixture(&input);
    let package = DocxPackage::open(&input).unwrap();
    let settings = print::PageSettings::default();
    let blocks = docx_print_blocks(&package.model, &package.images, settings);
    let manifest = print::spool_manifest(&blocks, settings).unwrap();
    let output = folder.path().join("document.pdf");
    assert_eq!(
        print::run_windows_print_helper(&manifest, Some(&output)).unwrap(),
        print::PrintOutcome::Printed
    );
    let bytes = std::fs::read(&output).unwrap();
    assert!(bytes.starts_with(b"%PDF-"));
    assert!(bytes.len() > 1000);
}

#[cfg(windows)]
#[test]
fn spreadsheet_pdf_export_paginates_and_writes_a_valid_pdf() {
    let folder = tempfile::tempdir().unwrap();
    let sheets = vec![liteoffice::xlsx::SpreadsheetModel {
        sheet_name: "Data".into(),
        cells: (0..60)
            .map(|row| liteoffice::xlsx::SpreadsheetCell {
                row,
                column: 0,
                value: format!("Row {row}"),
            })
            .collect(),
        row_count: 60,
        column_count: 1,
    }];
    let book = SpreadsheetDocument::from_sheets(sheets);
    let settings = print::PageSettings::default();
    let blocks = spreadsheet_print_blocks(&book, settings);
    assert!(blocks
        .iter()
        .any(|block| matches!(block, print::PrintBlock::PageBreak)));
    assert_eq!(
        blocks
            .iter()
            .filter(|block| matches!(block, print::PrintBlock::TableRow(_)))
            .count(),
        62
    );
    let manifest = print::spool_manifest(&blocks, settings).unwrap();
    let output = folder.path().join("workbook.pdf");
    assert_eq!(
        print::run_windows_print_helper(&manifest, Some(&output)).unwrap(),
        print::PrintOutcome::Printed
    );
    let bytes = std::fs::read(&output).unwrap();
    assert!(bytes.starts_with(b"%PDF-"));
    assert!(bytes.len() > 1000);
}

#[test]
fn spreadsheet_search_is_limited_to_the_selected_sheet() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("search-sheets.xlsx");
    std::fs::write(&source, b"protected").unwrap();
    let mut app = NotOfficeApp {
        opened_path: Some(source),
        spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
            liteoffice::xlsx::SpreadsheetModel {
                sheet_name: "First".into(),
                cells: vec![liteoffice::xlsx::SpreadsheetCell {
                    row: 0,
                    column: 0,
                    value: "needle".into(),
                }],
                row_count: 1,
                column_count: 1,
            },
            liteoffice::xlsx::SpreadsheetModel {
                sheet_name: "Second".into(),
                cells: vec![liteoffice::xlsx::SpreadsheetCell {
                    row: 0,
                    column: 0,
                    value: "needle".into(),
                }],
                row_count: 1,
                column_count: 1,
            },
        ])),
        ..Default::default()
    };
    app.search_query = "needle".into();
    app.refresh_search();
    assert_eq!(app.search_results.hits.len(), 1);
    assert!(matches!(
        app.search_results.hits[0].target,
        liteoffice::search::Target::Cell { sheet: 0, .. }
    ));
    app.spreadsheet.as_mut().unwrap().selected_sheet = 1;
    app.refresh_search();
    assert_eq!(app.search_results.hits.len(), 1);
    assert!(matches!(
        app.search_results.hits[0].target,
        liteoffice::search::Target::Cell { sheet: 1, .. }
    ));
}

#[test]
fn copy_paste_events_move_selected_range() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("range-events.xlsx");
        std::fs::write(&source, b"protected").unwrap();
        let mut app = NotOfficeApp {
            opened_path: Some(source),
            spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
                liteoffice::xlsx::SpreadsheetModel {
                    sheet_name: "Data".into(),
                    cells: vec![
                        liteoffice::xlsx::SpreadsheetCell {
                            row: 0,
                            column: 0,
                            value: "1".into(),
                        },
                        liteoffice::xlsx::SpreadsheetCell {
                            row: 0,
                            column: 1,
                            value: "2".into(),
                        },
                    ],
                    row_count: 2,
                    column_count: 2,
                },
            ])),
            ..Default::default()
        };
        app.edit_workbook_copy();
        {
            let book = app.spreadsheet.as_mut().unwrap();
            book.selected_cell = Some((0, 0));
            book.selection.range_start = Some((0, 0));
            book.selection.range_end = Some((0, 1));
        }
        let copy_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events: vec![egui::Event::Copy],
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let _ = ctx.run(copy_input, |ctx| app.handle_table_clipboard_shortcuts(ctx));
        assert!(matches!(
            app.spreadsheet.as_ref().unwrap().table_clipboard,
            Some(liteoffice::spreadsheet_ui::TableClipboard::Range(_))
        ));
        {
            let book = app.spreadsheet.as_mut().unwrap();
            book.selected_cell = Some((1, 0));
            book.selection.range_start = Some((1, 0));
            book.selection.range_end = Some((1, 1));
        }
        let paste_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events: vec![egui::Event::Paste("1\t2".into())],
            ..Default::default()
        };
        let _ = ctx.run(paste_input, |ctx| app.handle_table_clipboard_shortcuts(ctx));
        let book = app.spreadsheet.as_ref().unwrap();
        assert_eq!(book.sheets[0].cell_value(1, 0), "1");
        assert_eq!(book.sheets[0].cell_value(1, 1), "2");
        assert_eq!(book.paste_highlight, Some((0, 1, 0, 1, 1)));
    }
#[test]
fn row_copy_paste_uses_key_events() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("row-events.xlsx");
    std::fs::write(&source, b"protected").unwrap();
    let mut app = NotOfficeApp {
        opened_path: Some(source),
        spreadsheet: Some(SpreadsheetDocument::from_sheets(vec![
            liteoffice::xlsx::SpreadsheetModel {
                sheet_name: "Data".into(),
                cells: vec![
                    liteoffice::xlsx::SpreadsheetCell {
                        row: 0,
                        column: 0,
                        value: "1".into(),
                    },
                    liteoffice::xlsx::SpreadsheetCell {
                        row: 0,
                        column: 1,
                        value: "2".into(),
                    },
                ],
                row_count: 3,
                column_count: 2,
            },
        ])),
        ..Default::default()
    };
    app.edit_workbook_copy();
    app.spreadsheet.as_mut().unwrap().selection.row = Some(0);
    app.spreadsheet.as_mut().unwrap().selected_cell = None;
    let ctx = egui::Context::default();
    let modifiers = egui::Modifiers::CTRL;
    let copy_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))),
        modifiers,
        events: vec![egui::Event::Key {
            key: egui::Key::C,
            physical_key: Some(egui::Key::C),
            pressed: true,
            repeat: false,
            modifiers,
        }],
        ..Default::default()
    };
    let _ = ctx.run(copy_input, |ctx| app.handle_table_clipboard_shortcuts(ctx));
    assert!(matches!(
        app.spreadsheet.as_ref().unwrap().table_clipboard,
        Some(liteoffice::spreadsheet_ui::TableClipboard::Row(_))
    ));
    app.spreadsheet.as_mut().unwrap().selection.row = Some(1);
    let paste_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))),
        modifiers,
        events: vec![egui::Event::Key {
            key: egui::Key::V,
            physical_key: Some(egui::Key::V),
            pressed: true,
            repeat: false,
            modifiers,
        }],
        ..Default::default()
    };
    let _ = ctx.run(paste_input, |ctx| app.handle_table_clipboard_shortcuts(ctx));
    assert_eq!(app.spreadsheet.as_ref().unwrap().sheets[0].cell_value(1, 0), "1");
    assert_eq!(app.spreadsheet.as_ref().unwrap().sheets[0].cell_value(1, 1), "2");
}


/// Drives the real Windows print helper with every formatted-paragraph feature.
#[cfg(windows)]
#[test]
fn formatted_docx_pdf_export_honours_alignment_lists_and_document_margins() {
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("letter.docx");
    let words = "слово ".repeat(60);
    let long = "Ж".repeat(400);
    write_docx_xml_fixture(
        &input,
        &format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:pPr><w:ind w:firstLine="227"/><w:jc w:val="both"/></w:pPr><w:r><w:t xml:space="preserve">{words}</w:t></w:r><w:r><w:rPr><w:b/><w:u w:val="single"/><w:color w:val="FF0000"/></w:rPr><w:t>конец</w:t></w:r></w:p><w:p/><w:p><w:pPr><w:pageBreakBefore/><w:tabs><w:tab w:val="left" w:pos="4511"/></w:tabs><w:jc w:val="end"/></w:pPr><w:r><w:t>А</w:t><w:tab/><w:t>Б</w:t><w:br/><w:t>{long}</w:t></w:r></w:p><w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:left="567" w:right="1134" w:top="567" w:bottom="777"/></w:sectPr></w:body></w:document>"#
        ),
    );
    let package = DocxPackage::open(&input).unwrap();
    let mut app = NotOfficeApp {
        docx: Some(package),
        ..Default::default()
    };
    app.sync_document_page();
    let settings = app.print_settings;
    assert!((settings.margins().left - 10.0).abs() < 0.1);
    assert!((settings.margins().right - 20.0).abs() < 0.1);
    let package = app.docx.as_ref().unwrap();
    let blocks = docx_print_blocks(&package.model, &package.images, settings);
    let manifest = print::spool_manifest(&blocks, settings).unwrap();
    let output = folder.path().join("letter.pdf");
    assert_eq!(
        print::run_windows_print_helper(&manifest, Some(&output)).unwrap(),
        print::PrintOutcome::Printed
    );
    assert!(std::fs::read(&output).unwrap().starts_with(b"%PDF-"));
    app.ignore_document_page = true;
    app.sync_document_page();
    assert_eq!(app.print_settings.document, None);
}

#[test]
fn far_pages_are_skipped_without_losing_focus_height_or_search_jumps() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("long.docx");
    let mut body = "<w:p><w:r><w:t>Начало</w:t></w:r></w:p>".to_owned();
    for index in 0..400 {
        body += &format!("<w:p><w:r><w:t>Абзац {index}</w:t></w:r></w:p>");
    }
    body += "<w:p><w:r><w:t>Финиш</w:t></w:r></w:p>";
    write_docx_xml_fixture(
        &path,
        &format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
        ),
    );
    let ctx = egui::Context::default();
    let mut app = NotOfficeApp {
        zoom: 1.0,
        ..Default::default()
    };
    app.request_open_path(path);
    fn painted(shape: &egui::Shape, text: &str) -> bool {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().any(|shape| painted(shape, text)),
            egui::Shape::Text(shape) => shape.galley.job.text == text,
            _ => false,
        }
    }
    let frame = |app: &mut NotOfficeApp, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        ctx.run(input, |ctx| app.show(ctx))
    };
    for _ in 0..10 {
        let _ = frame(&mut app, vec![]);
    }
    let first_editor = docx_editor_id(app.docx_editor_generation, 0);
    assert_eq!(ctx.memory(|memory| memory.focused()), Some(first_editor));

    app.search_active = true;
    app.search_query = "Финиш".into();
    app.search_dirty = true;
    app.search_scroll_requested = true;
    let mut found = false;
    for _ in 0..60 {
        let output = frame(&mut app, vec![]);
        found = output
            .shapes
            .iter()
            .any(|shape| painted(&shape.shape, "Финиш"));
    }
    assert!(found, "search must scroll to the last page");
    // The first page is far away now, yet its editor still receives text.
    assert_eq!(ctx.memory(|memory| memory.focused()), Some(first_editor));
    let _ = frame(&mut app, vec![egui::Event::Text("Ё".into())]);
    assert!(loaded_docx_text(&app).contains('Ё'));
}

/// Drives the whole window with real pointer and keyboard events.
struct Screen {
    ctx: egui::Context,
    app: NotOfficeApp,
    time: f64,
}

impl Screen {
    fn open(path: &Path) -> Self {
        let mut app = NotOfficeApp {
            zoom: 1.0,
            ..Default::default()
        };
        app.request_open_path(path.to_path_buf());
        let mut screen = Self {
            ctx: egui::Context::default(),
            app,
            time: 0.0,
        };
        for _ in 0..5 {
            screen.frame(vec![]);
        }
        screen
    }

    fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        self.time += 0.4;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        self.ctx.run(input, |ctx| self.app.show(ctx))
    }

    fn pointer(&mut self, pos: egui::Pos2, pressed: bool) {
        self.frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            },
        ]);
    }

    fn click(&mut self, pos: egui::Pos2) {
        self.frame(vec![egui::Event::PointerMoved(pos)]);
        self.pointer(pos, true);
        self.pointer(pos, false);
        self.frame(vec![]);
    }

    fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        let event = |pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        self.time += 0.4;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(self.time),
            modifiers,
            events: vec![event(true), event(false)],
            ..Default::default()
        };
        let _ = self.ctx.run(input, |ctx| self.app.show(ctx));
        self.frame(vec![]);
    }

    fn type_text(&mut self, text: &str) {
        for character in text.chars() {
            self.frame(vec![egui::Event::Text(character.to_string())]);
        }
        self.frame(vec![]);
    }

    /// Screen rectangle of a painted text.
    fn find(&mut self, text: &str) -> egui::Rect {
        fn search(shape: &egui::Shape, text: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| search(shape, text)),
                egui::Shape::Text(shape) if shape.galley.job.text == text => {
                    Some(shape.galley.rect.translate(shape.pos.to_vec2()))
                }
                _ => None,
            }
        }
        let output = self.frame(vec![]);
        output
            .shapes
            .iter()
            .find_map(|shape| search(&shape.shape, text))
            .unwrap_or_else(|| panic!("{text:?} is not on screen"))
    }

    fn model(&self) -> &DocumentModel {
        &self.app.docx.as_ref().unwrap().model
    }

    fn selected_text(&self) -> String {
        let (start, end) = self.app.docx_selection.unwrap().range();
        self.model().range_text(start, end)
    }
}

const COMMAND: egui::Modifiers = egui::Modifiers {
    alt: false,
    ctrl: true,
    shift: false,
    mac_cmd: false,
    command: true,
};

fn two_paragraph_screen(folder: &Path) -> Screen {
    let path = folder.join("selection.docx");
    write_docx_xml_fixture(
        &path,
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Первый абзац</w:t></w:r></w:p><w:p/><w:p><w:r><w:t xml:space="preserve">Второй </w:t></w:r><w:r><w:rPr><w:sz w:val="40"/></w:rPr><w:t>крупный</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Ячейка</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#,
    );
    Screen::open(&path)
}

#[test]
fn select_all_survives_clicks_on_the_toolbar_and_typing_a_font_size() {
    let folder = tempfile::tempdir().unwrap();
    for with_button in [false, true] {
        let mut screen = two_paragraph_screen(folder.path());
        let text = screen.find("Первый абзац");
        screen.click(text.center());
        if with_button {
            let button = screen.find("Выделить всё").center();
            screen.click(button);
        } else {
            screen.key(egui::Key::A, COMMAND);
        }
        assert!(screen.app.all_docx_selected());
        // An empty part of the toolbar, then the size field itself.
        let label = screen.find("Шрифт");
        screen.click(label.center());
        assert!(screen.app.all_docx_selected(), "toolbar click");
        let size = screen.find("12.0 pt").center();
        screen.click(size);
        assert!(screen.app.all_docx_selected(), "size field click");
        screen.key(egui::Key::A, COMMAND);
        screen.type_text("14");
        screen.key(egui::Key::Enter, Default::default());
        assert!(screen.app.all_docx_selected(), "after Enter");
        assert!(screen
            .model()
            .paragraphs
            .iter()
            .flat_map(|paragraph| &paragraph.fragments)
            .all(|fragment| fragment.font_size_half_points == Some(28)));
        assert_eq!(screen.app.undo_stack.len(), 1, "one undo step");
        // The keyboard is back in the document: Ctrl+Z works at once.
        screen.key(egui::Key::Z, COMMAND);
        assert!(!screen.app.is_dirty());
    }
}

#[test]
fn a_size_typed_before_clicking_the_document_goes_to_the_old_selection() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let first = screen.find("Первый абзац");
    screen.click(first.center());
    screen.key(egui::Key::Home, Default::default());
    screen.key(egui::Key::End, egui::Modifiers::SHIFT);
    assert_eq!(screen.selected_text(), "Первый абзац");
    let size = screen.find("12.0 pt").center();
    screen.click(size);
    screen.key(egui::Key::A, COMMAND);
    screen.type_text("18");
    let second = screen.find("Второй крупный").center();
    screen.click(second);
    let sizes: Vec<_> = screen
        .model()
        .paragraphs
        .iter()
        .flat_map(|paragraph| &paragraph.fragments)
        .map(|fragment| fragment.font_size_half_points)
        .collect();
    assert_eq!(sizes, [Some(36), None, Some(40), None]);
    // Escape and a visit without typing change nothing.
    let before = screen.model().clone();
    for key in [Some(egui::Key::Escape), None] {
        let size = screen.find("20.0 pt").center();
        screen.click(size);
        if let Some(key) = key {
            screen.type_text("9");
            screen.key(key, Default::default());
        }
        let second = screen.find("Второй крупный").center();
        screen.click(second);
        assert!(*screen.model() == before, "{key:?}");
    }
}

#[test]
fn dragging_selects_across_paragraphs_and_keys_act_on_the_selection() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let first = screen.find("Первый абзац");
    let second = screen.find("Второй крупный");
    screen.frame(vec![egui::Event::PointerMoved(first.left_center())]);
    screen.pointer(first.left_center() + egui::vec2(1.0, 0.0), true);
    screen.frame(vec![egui::Event::PointerMoved(first.center())]);
    screen.frame(vec![egui::Event::PointerMoved(second.center())]);
    screen.frame(vec![egui::Event::PointerMoved(second.right_center())]);
    screen.pointer(second.right_center(), false);
    screen.frame(vec![]);
    assert_eq!(screen.selected_text(), "Первый абзац\n\nВторой крупный");
    // Bold from the toolbar keeps the selection and formats all of it.
    let bold = screen.find("B").center();
    screen.click(bold);
    assert_eq!(screen.selected_text(), "Первый абзац\n\nВторой крупный");
    let formats: Vec<_> = screen
        .model()
        .paragraphs
        .iter()
        .flat_map(|paragraph| &paragraph.fragments)
        .map(|fragment| fragment.format.bold)
        .collect();
    assert_eq!(formats, [true, true, true, false]);
    let output = screen.frame(vec![egui::Event::Copy]);
    assert_eq!(
        copied_text(&output),
        "Первый абзац\n\nВторой крупный"
    );
    // Typing replaces the selection and continues in the same place.
    screen.type_text("Новое");
    let texts: Vec<_> = screen.model().paragraphs.iter().map(|p| p.text()).collect();
    assert_eq!(texts, ["Новое", "Ячейка"]);
    screen.app.undo();
    screen.app.undo();
    assert_eq!(screen.model().paragraphs[2].text(), "Второй крупный");
}

#[test]
fn only_the_selected_word_is_formatted() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let first = screen.find("Первый абзац");
    // A caret inside a word formats that word.
    screen.click(first.left_center() + egui::vec2(12.0, 0.0));
    let bold = screen.find("B").center();
    screen.click(bold);
    let runs: Vec<_> = screen.model().paragraphs[0]
        .fragments
        .iter()
        .map(|fragment| (fragment.text.as_str(), fragment.format.bold))
        .collect();
    assert_eq!(runs, [("Первый", true), (" абзац", false)]);
    let saved = folder.path().join("saved.docx");
    assert!(screen.app.save_document_to(saved.clone()));
    let reopened = DocxPackage::open(&saved).unwrap();
    assert!(reopened.model.same_content(screen.model()));
    // Undo still works after a save, and so does the next save.
    screen.app.undo();
    assert!(screen.app.save_document_to(saved.clone()));
    let reopened = DocxPackage::open(&saved).unwrap();
    assert!(!reopened.model.paragraphs[0].fragments[0].format.bold);
}

#[test]
fn arrows_walk_through_paragraphs_and_typing_is_one_undo_step() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let first = screen.find("Первый абзац");
    screen.click(first.center());
    let head = |screen: &Screen| screen.app.docx_selection.unwrap().head;
    screen.key(egui::Key::ArrowDown, Default::default());
    assert_eq!(head(&screen).paragraph, 1, "the empty paragraph too");
    screen.key(egui::Key::ArrowDown, Default::default());
    assert_eq!(head(&screen).paragraph, 2);
    screen.key(egui::Key::Home, Default::default());
    let at = |paragraph, offset| DocPosition { paragraph, offset };
    screen.key(egui::Key::ArrowLeft, Default::default());
    assert_eq!(head(&screen), at(1, 0));
    screen.key(egui::Key::ArrowLeft, Default::default());
    assert_eq!(head(&screen), at(0, 12));
    screen.key(egui::Key::ArrowRight, Default::default());
    screen.key(egui::Key::ArrowRight, Default::default());
    assert_eq!(head(&screen), at(2, 0));
    screen.key(egui::Key::ArrowUp, egui::Modifiers::SHIFT);
    screen.key(egui::Key::ArrowUp, egui::Modifiers::SHIFT);
    assert_eq!(head(&screen).paragraph, 0);
    assert!(screen.app.docx_selection.unwrap().spans);
    screen.key(egui::Key::ArrowRight, Default::default());
    assert_eq!(head(&screen), at(2, 0));
    screen.type_text("Слово другое");
    assert!(screen.model().paragraphs[2].text().starts_with("Слово другоеВторой"));
    assert_eq!(screen.app.undo_stack.len(), 3, "word, space, word");
    screen.key(egui::Key::Z, COMMAND);
    assert!(screen.model().paragraphs[2].text().starts_with("Слово Второй"));
}

#[test]
fn list_buttons_mark_every_selected_paragraph() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    screen.app.select_all_docx();
    let texts = |screen: &Screen| -> Vec<String> {
        screen.model().paragraphs.iter().map(|p| p.text()).collect()
    };
    let original = texts(&screen);
    screen.app.toggle_docx_list(true);
    assert_eq!(texts(&screen), ["1. Первый абзац", "", "2. Второй крупный", "3. Ячейка"]);
    screen.app.toggle_docx_list(false);
    assert_eq!(texts(&screen)[2], "• Второй крупный");
    screen.app.toggle_docx_list(false);
    assert_eq!(texts(&screen), original);
}

fn sheet_screen(rows: usize) -> Screen {
    let mut book = SpreadsheetDocument::from_sheets(vec![liteoffice::xlsx::SpreadsheetModel {
        sheet_name: "Data".into(),
        cells: (0..rows)
            .flat_map(|row| {
                (0..2).map(move |column| liteoffice::xlsx::SpreadsheetCell {
                    row,
                    column,
                    value: format!("{}", row * 10 + column),
                })
            })
            .collect(),
        row_count: rows,
        column_count: 2,
    }]);
    book.editor = Some(liteoffice::workbook_edit::WorkbookEditor::new(
        "source.xls".into(),
        &book.sheets,
    ));
    let mut screen = Screen {
        ctx: egui::Context::default(),
        app: NotOfficeApp {
            zoom: 1.0,
            spreadsheet: Some(book),
            opened_path: Some("source.xls".into()),
            ..Default::default()
        },
        time: 0.0,
    };
    for _ in 0..5 {
        screen.frame(vec![]);
    }
    screen
}

#[test]
fn sheet_formatting_covers_the_selection_and_keeps_formulas() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = sheet_screen(3);
    let book = screen.app.spreadsheet.as_mut().unwrap();
    book.formulas.insert((0, 1, 1), "=A1+A2".into());
    book.editor.as_mut().unwrap().formulas = book.formulas.clone();
    screen.key(egui::Key::A, COMMAND);
    let book = screen.app.spreadsheet.as_ref().unwrap();
    assert_eq!(book.selection.range_end, Some((2, 1)));
    let size = screen.find("12").center();
    screen.click(size);
    screen.key(egui::Key::A, COMMAND);
    screen.type_text("20");
    screen.key(egui::Key::Enter, Default::default());
    let book = screen.app.spreadsheet.as_ref().unwrap();
    assert_eq!(book.selection.range_end, Some((2, 1)), "selection is kept");
    for row in 0..3 {
        for column in 0..2 {
            assert_eq!(book.formats[&(0, row, column)].size, 20, "{row}:{column}");
        }
    }
    assert_eq!(book.formulas[&(0, 1, 1)], "=A1+A2");
    assert!(screen.app.save_document_to(folder.path().join("sheet.xlsx")));
    screen.app.undo();
    assert!(screen.app.spreadsheet.as_ref().unwrap().formats.is_empty());
}

#[test]
fn numbers_typed_with_a_decimal_comma_stay_numbers() {
    let mut screen = sheet_screen(2);
    screen.app.decimal_separator = DecimalSeparator::Comma;
    let cell = screen.find("11").center();
    screen.click(cell);
    screen.key(egui::Key::A, COMMAND);
    let cell = screen.find("11").center();
    screen.click(cell);
    for _ in 0..3 {
        screen.key(egui::Key::Backspace, Default::default());
    }
    screen.type_text("2,5");
    screen.key(egui::Key::Enter, Default::default());
    let value = |screen: &Screen| {
        let book = screen.app.spreadsheet.as_ref().unwrap();
        book.selected_sheet().unwrap().cell_value(1, 1).to_owned()
    };
    assert_eq!(value(&screen), "2.5");
}

#[test]
fn large_sheets_can_be_paged_and_cleared_quickly() {
    let mut screen = sheet_screen(20_000);
    screen.find("Строки 1–200 из 20000");
    let started = std::time::Instant::now();
    let row = screen.find("▶");
    // The first arrow belongs to the toolbar, the pager one follows its label.
    let label = screen.find("Строки 1–200 из 20000");
    screen.click(egui::pos2(label.right() + 16.0, label.center().y));
    assert!(row.is_positive());
    screen.find("Строки 201–400 из 20000");
    screen.app.select_all_cells();
    let before = screen.app.workbook_snapshot();
    assert!(screen.app.spreadsheet.as_mut().unwrap().clear_selected_range());
    screen.app.record_workbook_edit(before);
    screen.app.undo();
    let book = screen.app.spreadsheet.as_ref().unwrap();
    assert_eq!(book.selected_sheet().unwrap().cells.len(), 40_000);
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}

#[test]
fn deleting_a_row_that_only_has_colour_can_be_undone() {
    let mut screen = sheet_screen(2);
    let book = screen.app.spreadsheet.as_mut().unwrap();
    book.selection.row = Some(5);
    assert!(book.set_selection_fill(Some([1, 2, 3])));
    assert!(book.delete_selected_row_or_column());
    assert!(book.formats.is_empty());
}

#[test]
fn enter_backspace_and_delete_work_with_paragraphs() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let texts = |screen: &Screen| -> Vec<String> {
        screen.model().paragraphs.iter().map(|p| p.text()).collect()
    };
    let original = texts(&screen);
    let first = screen.find("Первый абзац");
    screen.click(first.center());
    screen.key(egui::Key::End, Default::default());
    screen.key(egui::Key::Enter, Default::default());
    screen.type_text("Новый");
    assert_eq!(texts(&screen)[..3], ["Первый абзац", "Новый", ""]);
    assert_eq!(screen.model().paragraphs.len(), 5);
    // Down into the empty line of the source, which now accepts text too.
    screen.key(egui::Key::ArrowDown, Default::default());
    screen.type_text("Пусто");
    assert_eq!(texts(&screen)[2], "Пусто");
    let saved = folder.path().join("saved.docx");
    assert!(screen.app.save_document_to(saved.clone()));
    assert_eq!(
        DocxPackage::open(&saved).unwrap().model.paragraphs[1].text(),
        "Новый"
    );
    screen.key(egui::Key::Home, Default::default());
    screen.key(egui::Key::Backspace, Default::default());
    assert_eq!(texts(&screen)[1], "НовыйПусто");
    // The caret stands at the joint.
    screen.type_text("-");
    assert_eq!(texts(&screen)[1], "Новый-Пусто");
    screen.key(egui::Key::End, Default::default());
    screen.key(egui::Key::Delete, Default::default());
    assert_eq!(texts(&screen)[1], "Новый-ПустоВторой крупный");
    // A line break inside the paragraph is still available.
    screen.key(egui::Key::Enter, egui::Modifiers::SHIFT);
    assert!(texts(&screen)[1].contains("Пусто\n"));
    assert_eq!(screen.model().paragraphs.len(), 3);
    for _ in 0..20 {
        screen.key(egui::Key::Z, COMMAND);
    }
    assert_eq!(texts(&screen), original);
    assert!(!screen.app.is_dirty() || screen.app.opened_path.as_deref() == Some(&saved));
}

#[test]
fn keys_pressed_within_one_frame_keep_their_order() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let first = screen.find("Первый абзац");
    screen.click(first.center());
    screen.key(egui::Key::End, Default::default());
    let enter = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    };
    screen.frame(vec![
        egui::Event::Text("а".into()),
        enter,
        egui::Event::Text("б".into()),
    ]);
    screen.frame(vec![]);
    assert_eq!(screen.model().paragraphs[0].text(), "Первый абзаца");
    assert_eq!(screen.model().paragraphs[1].text(), "б");
    screen.frame(vec![egui::Event::Paste("в\r\nг".into())]);
    assert_eq!(screen.model().paragraphs[1].text(), "бв");
    assert_eq!(screen.model().paragraphs[2].text(), "г");
}

#[test]
fn enter_continues_and_ends_a_typed_list() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let first = screen.find("Первый абзац");
    screen.click(first.center());
    screen.app.toggle_docx_list(true);
    screen.key(egui::Key::End, Default::default());
    screen.key(egui::Key::Enter, Default::default());
    screen.type_text("Ещё");
    assert_eq!(screen.model().paragraphs[1].text(), "2. Ещё");
    screen.key(egui::Key::Enter, Default::default());
    assert_eq!(screen.model().paragraphs[2].text(), "3. ");
    screen.key(egui::Key::Enter, Default::default());
    assert_eq!(screen.model().paragraphs[2].text(), "");
    assert_eq!(screen.model().paragraphs.len(), 6);
}

#[test]
fn images_follow_paragraph_edits_and_undo() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("image.docx");
    write_print_fixture(&path);
    let mut screen = Screen::open(&path);
    let place = |screen: &Screen| screen.app.docx.as_ref().unwrap().images[0].paragraph_index;
    let before = place(&screen);
    let text = screen.find("Кириллица: Ёжик. PAGE-ONE");
    screen.click(text.center());
    screen.key(egui::Key::Enter, Default::default());
    assert_eq!(place(&screen), before + 1);
    screen.app.undo();
    assert_eq!(place(&screen), before);
}

#[test]
fn typing_in_a_cell_and_another_edit_undo_in_order() {
    let mut screen = sheet_screen(3);
    let original = screen.app.workbook_snapshot();
    let cell = screen.find("21").center();
    screen.click(cell);
    screen.type_text("7");
    assert!(screen.app.workbook_edit_before.is_some(), "the cell is open");
    let before = screen.app.workbook_snapshot();
    let book = screen.app.spreadsheet.as_mut().unwrap();
    assert!(book.insert_row_after_selected());
    screen.app.record_workbook_edit(before.clone());
    screen.app.undo();
    assert!(screen.app.workbook_snapshot() == before, "typed value is back");
    screen.app.undo();
    assert!(screen.app.workbook_snapshot() == original, "original is back");
}

#[test]
fn thousands_of_paragraphs_are_joined_and_pasted_quickly() {
    let lines = "строка\n".repeat(20_000);
    let mut model = formatted_paragraph("<w:p><w:r><w:t>Начало конец</w:t></w:r></w:p>");
    let started = std::time::Instant::now();
    let at = |paragraph, offset| DocPosition { paragraph, offset };
    assert_eq!(model.insert_paragraphs(at(0, 7), at(0, 7), &lines), at(20_000, 0));
    assert_eq!(model.paragraphs[0].text(), "Начало строка");
    assert_eq!(model.paragraphs[20_000].text(), "конец");
    assert_eq!(model.replace_range(at(0, 7), at(20_000, 0), ""), at(0, 7));
    assert_eq!(model.paragraphs.len(), 1);
    assert_eq!(model.paragraphs[0].text(), "Начало конец");
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
}

#[test]
fn numbers_typed_into_other_fields_never_replace_the_document() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let before = screen.model().clone();
    screen.app.select_all_docx();
    let zoom = screen.find("100%").center();
    screen.click(zoom);
    screen.key(egui::Key::A, COMMAND);
    screen.type_text("150");
    screen.key(egui::Key::Backspace, Default::default());
    screen.key(egui::Key::Enter, Default::default());
    assert!(*screen.model() == before);
    assert!(screen.app.undo_stack.is_empty());
}

#[test]
fn formats_of_empty_cells_are_saved() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("colours.xlsx");
    let mut screen = sheet_screen(2);
    let book = screen.app.spreadsheet.as_mut().unwrap();
    book.selected_cell = Some((5, 3));
    assert!(book.set_selection_fill(Some([10, 20, 30])));
    book.selected_cell = None;
    book.selection.range_start = Some((0, 0));
    book.selection.range_end = Some((0, 1));
    assert!(book.set_selection_fill(Some([1, 2, 3])));
    assert!(book.clear_selected_range());
    assert!(screen.app.save_document_to(path.clone()), "{}", screen.app.status);
    assert!(!screen.app.is_dirty());
    let saved = XlsxPackage::open(&path).unwrap();
    assert_eq!(saved.formats[&(0, 5, 3)].fill, Some([10, 20, 30]));
    assert_eq!(saved.formats[&(0, 0, 1)].fill, Some([1, 2, 3]));
    assert_eq!(saved.model.cell_value(1, 0), "10");
    assert_eq!(saved.model.cell_value(0, 0), "");
}

#[test]
fn an_idle_window_does_not_redraw_itself() {
    let folder = tempfile::tempdir().unwrap();
    let text = folder.path().join("note.txt");
    std::fs::write(&text, "Заметка").unwrap();
    let screens = [
        two_paragraph_screen(folder.path()),
        Screen::open(&text),
        sheet_screen(300),
    ];
    for (index, mut screen) in screens.into_iter().enumerate() {
        for _ in 0..20 {
            screen.frame(vec![]);
        }
        let immediate = (0..20)
            .filter(|_| {
                let output = screen.frame(vec![]);
                output.viewport_output[&egui::ViewportId::ROOT]
                    .repaint_delay
                    .is_zero()
            })
            .count();
        // A blinking caret asks for a few frames of its own.
        assert!(
            immediate < 10,
            "{index}: {immediate} {:?}",
            screen.ctx.repaint_causes()
        );
    }
}

fn copied_text(output: &egui::FullOutput) -> String {
    let mut commands = output.platform_output.commands.iter();
    commands
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

#[test]
fn a_size_typed_before_clicking_another_cell_goes_to_the_old_selection() {
    for escape in [false, true] {
        let mut screen = sheet_screen(3);
        let cell = screen.find("0").center();
        screen.click(cell);
        let size = screen.find("12").center();
        screen.click(size);
        screen.key(egui::Key::A, COMMAND);
        screen.type_text("20");
        if escape {
            screen.key(egui::Key::Escape, Default::default());
        }
        let other = screen.find("21").center();
        screen.click(other);
        let book = screen.app.spreadsheet.as_ref().unwrap();
        assert_eq!(book.selected_cell, Some((2, 1)));
        let sizes: Vec<_> = book.formats.iter().map(|(key, f)| (*key, f.size)).collect();
        let expected = if escape { vec![] } else { vec![((0, 0, 0), 20)] };
        assert_eq!(sizes, expected, "escape {escape}");
    }
}

#[test]
fn typing_goes_on_in_the_document_after_toolbar_clicks() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    let first = screen.find("Первый абзац");
    screen.click(first.right_center() - egui::vec2(1.0, 0.0));
    screen.key(egui::Key::End, Default::default());
    screen.key(egui::Key::Home, egui::Modifiers::SHIFT);
    for button in ["B", "U", "Шрифт"] {
        let place = screen.find(button).center();
        screen.click(place);
        assert_eq!(screen.selected_text(), "Первый абзац", "{button}");
    }
    screen.key(egui::Key::End, Default::default());
    screen.type_text("!");
    let label = screen.find("Шрифт").center();
    screen.click(label);
    screen.key(egui::Key::Enter, Default::default());
    screen.type_text("Новый");
    let bullet = screen.find("•").center();
    screen.click(bullet);
    screen.type_text(" пункт");
    let texts: Vec<_> = screen.model().paragraphs.iter().map(|p| p.text()).collect();
    assert_eq!(
        texts,
        ["Первый абзац!", "• Новый пункт", "", "Второй крупный", "Ячейка"]
    );
    assert!(screen.model().paragraphs[0].fragments[0].format.bold);
}

#[test]
fn replacing_after_a_search_types_into_the_replacement() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    screen.key(egui::Key::F, COMMAND);
    screen.type_text("абзац");
    screen.key(egui::Key::H, COMMAND);
    screen.type_text("раздел");
    let all = screen.find("Заменить всё").center();
    screen.click(all);
    assert_eq!(screen.model().paragraphs[0].text(), "Первый раздел");
    assert_eq!(screen.app.search_query, "абзац");
}

#[test]
fn table_cells_of_one_row_are_level_and_underlines_stay_near_the_text() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("look.docx");
    let cell = "<w:tc><w:p><w:r><w:t>Я</w:t></w:r></w:p></w:tc>".repeat(4);
    let look = r#"<w:p><w:pPr><w:spacing w:line="720" w:lineRule="auto"/></w:pPr><w:r><w:rPr><w:u w:val="single"/></w:rPr><w:t>Черта</w:t></w:r></w:p>"#;
    write_docx_xml_fixture(
        &path,
        &format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{look}<w:tbl><w:tr>{cell}</w:tr></w:tbl></w:body></w:document>"#
        ),
    );
    let mut screen = Screen::open(&path);
    screen.frame(vec![]);
    let hits: Vec<_> = {
        let output = screen.frame(vec![]);
        fn texts<'a>(shape: &'a egui::Shape, found: &mut Vec<&'a egui::epaint::TextShape>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, found)),
                egui::Shape::Text(text) => found.push(text),
                _ => {}
            }
        }
        let mut found = Vec::new();
        output.shapes.iter().for_each(|shape| texts(&shape.shape, &mut found));
        let line = found.iter().find(|text| text.galley.job.text == "Черта").unwrap();
        let row = &line.galley.rows[0];
        let lines = &row.visuals.mesh.vertices[row.visuals.glyph_vertex_range.end..];
        let lowest = lines.iter().map(|vertex| vertex.pos.y).fold(0.0, f32::max);
        let below = lowest - row.glyphs[0].pos.y;
        assert!(!lines.is_empty() && (0.0..5.0).contains(&below), "{below}");
        found
            .iter()
            .filter(|text| text.galley.job.text == "Я")
            .map(|text| text.pos.y)
            .collect()
    };
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|y| *y == hits[0]), "{hits:?}");
}

#[test]
fn decimal_commas_of_a_text_table_become_numbers_in_the_workbook() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("prices.csv");
    std::fs::write(&path, "Товар;Цена\nА;1,5\nБ;-0,25\nВ;1,2,3\n").unwrap();
    let mut screen = Screen::open(&path);
    screen.app.edit_workbook_copy();
    assert!(!screen.app.can_undo());
    screen.app.spreadsheet.as_mut().unwrap().selected_cell = Some((0, 2));
    screen.app.paste_range_text("2,5\t007\n").unwrap();
    let copy = folder.path().join("prices.xlsx");
    assert!(screen.app.save_document_to(copy.clone()));
    let mut archive = zip::ZipArchive::new(File::open(copy).unwrap()).unwrap();
    let mut xml = String::new();
    let mut sheet = archive.by_name("xl/worksheets/sheet1.xml").unwrap();
    std::io::Read::read_to_string(&mut sheet, &mut xml).unwrap();
    for number in ["<v>1.5</v>", "<v>-0.25</v>", "<v>2.5</v>"] {
        assert!(xml.contains(number), "{number}");
    }
    for text in [">1,2,3<", ">007<"] {
        assert!(xml.contains(text), "{text}");
    }
}

fn sized_screen(folder: &Path) -> Screen {
    let path = folder.join("sizes.docx");
    let paragraph = |size: u16, text: &str| {
        format!(r#"<w:p><w:r><w:rPr><w:sz w:val="{size}"/></w:rPr><w:t>{text}</w:t></w:r></w:p>"#)
    };
    let body = [
        paragraph(160, "Огромный"),
        paragraph(28, "Средний"),
        paragraph(10, "Крошечный"),
        "<w:p/>".into(),
    ];
    write_docx_xml_fixture(
        &path,
        &format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{}</w:body></w:document>"#,
            body.concat()
        ),
    );
    Screen::open(&path)
}

fn sizes(screen: &Screen) -> Vec<Option<u16>> {
    let paragraphs = screen.model().paragraphs.iter();
    paragraphs
        .filter_map(|paragraph| paragraph.fragments.first())
        .map(|fragment| fragment.font_size_half_points)
        .collect()
}

#[test]
fn looking_at_unusual_sizes_never_changes_them() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = sized_screen(folder.path());
    for text in ["Крошечный", "Огромный"] {
        let place = screen.find(text).center();
        screen.click(place);
    }
    assert!(!screen.app.is_dirty());
    assert_eq!(sizes(&screen)[..3], [Some(160), Some(28), Some(10)]);
    // A visit to the field with mixed sizes selected.
    screen.app.select_all_docx();
    let field = screen.find("12.0 pt").center();
    screen.click(field);
    let middle = screen.find("Средний").center();
    screen.click(middle);
    assert!(!screen.app.is_dirty());
}

#[test]
fn a_typed_size_always_goes_to_the_text_selected_before() {
    let folder = tempfile::tempdir().unwrap();
    for (typed, next) in [("12", "Средний"), ("14", "Средний"), ("20", "")] {
        let mut screen = sized_screen(folder.path());
        screen.app.select_all_docx();
        let field = screen.find("12.0 pt").center();
        screen.click(field);
        screen.key(egui::Key::A, COMMAND);
        screen.type_text(typed);
        let below = screen.find("Крошечный").left_bottom() + egui::vec2(3.0, 14.0);
        let place = if next.is_empty() {
            below
        } else {
            screen.find(next).center()
        };
        screen.click(place);
        screen.frame(vec![]);
        let size = typed.parse::<u16>().unwrap() * 2;
        assert_eq!(sizes(&screen)[..3], [Some(size); 3], "{typed} {next}");
        assert_eq!(screen.app.undo_stack.len(), 1);
    }
}

#[test]
fn formats_that_could_not_be_saved_are_refused() {
    let mut screen = sheet_screen(10_000);
    let book = screen.app.spreadsheet.as_mut().unwrap();
    book.sheets[0].column_count = 30;
    book.select_all();
    assert!(!book.set_selection_fill(Some([1, 2, 3])));
    assert!(book.formats.is_empty());
    screen.frame(vec![]);
    assert!(screen.app.status.contains("250 000"), "{}", screen.app.status);
}

#[test]
fn a_sheet_on_screen_keeps_the_paper_size() {
    let folder = tempfile::tempdir().unwrap();
    let mut screen = two_paragraph_screen(folder.path());
    for zoom in [0.5, 1.0] {
        screen.app.zoom = zoom;
        screen.frame(vec![]);
        let settings = screen.app.print_settings.sanitized();
        let expected = settings.page_size_mm().1 * PIXELS_PER_POINT * 72.0 / 25.4 * zoom;
        let output = screen.frame(vec![]);
        fn tallest(shape: &egui::Shape) -> f32 {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().map(tallest).fold(0.0, f32::max),
                egui::Shape::Rect(rect) if rect.fill == ui_theme::page() => rect.rect.height(),
                _ => 0.0,
            }
        }
        let drawn = output.shapes.iter().map(|shape| tallest(&shape.shape));
        let height = drawn.fold(0.0, f32::max);
        assert!((height - expected).abs() < 3.0, "{zoom}: {height} {expected}");
    }
}
