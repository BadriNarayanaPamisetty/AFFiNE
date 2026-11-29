//! Offscreen PNG visual parity evidence renderer for `affine:database`
//! (`Table`, `Kanban`, `Calendar`) in Light & Dark desktop (`1280×860`) and Phone (`390×844`).

use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use blocksuite_playground_doc::schema::{
    BlockSpec, DatabaseCellSpec, DatabaseColumnSpec, DatabaseSpec, DatabaseViewSpec, ParagraphType,
};
use playground::{HOME_PAGE_ID, PlaygroundOptions, PlaygroundTheme, room_client::DocState};
use serde_json::json;

use super::{
    s3_evidence_fixtures::{new_doc_state, save_session_png},
    start_headless_session,
};

fn build_db_visual_doc(extra_overflow_views: bool) -> Result<(DocState, String)> {
    let mut state = new_doc_state("Database Visual Parity")?;
    let db_id = "db-visual".to_string();
    {
        let page = state.workspace.page_mut(HOME_PAGE_ID).unwrap();
        let mut cells = BTreeMap::new();
        cells.insert(
            "row-1".into(),
            BTreeMap::from([
                (
                    "col-status".into(),
                    DatabaseCellSpec::Text("opt-doing".into()),
                ),
                (
                    "col-tags".into(),
                    DatabaseCellSpec::MultiSelect(vec![
                        "tag-ui".into(),
                        "tag-rust".into(),
                        "tag-core".into(),
                    ]),
                ),
                ("col-budget".into(), DatabaseCellSpec::Number(4800.0)),
                ("col-progress".into(), DatabaseCellSpec::Integer(72)),
                ("col-done".into(), DatabaseCellSpec::Bool(false)),
                (
                    "col-due".into(),
                    DatabaseCellSpec::Integer(1_773_014_400_000),
                ),
                (
                    "col-end".into(),
                    DatabaseCellSpec::Integer(1_773_187_200_000),
                ),
            ]),
        );
        cells.insert(
            "row-2".into(),
            BTreeMap::from([
                (
                    "col-status".into(),
                    DatabaseCellSpec::Text("opt-todo".into()),
                ),
                (
                    "col-tags".into(),
                    DatabaseCellSpec::MultiSelect(vec!["tag-core".into(), "tag-ui".into()]),
                ),
                ("col-budget".into(), DatabaseCellSpec::Number(2400.0)),
                ("col-progress".into(), DatabaseCellSpec::Integer(35)),
                ("col-done".into(), DatabaseCellSpec::Bool(false)),
                (
                    "col-due".into(),
                    DatabaseCellSpec::Integer(1_773_273_600_000),
                ),
            ]),
        );
        cells.insert(
            "row-3".into(),
            BTreeMap::from([
                (
                    "col-status".into(),
                    DatabaseCellSpec::Text("opt-done".into()),
                ),
                (
                    "col-tags".into(),
                    DatabaseCellSpec::MultiSelect(vec!["tag-rust".into()]),
                ),
                ("col-budget".into(), DatabaseCellSpec::Number(6200.0)),
                ("col-progress".into(), DatabaseCellSpec::Integer(100)),
                ("col-done".into(), DatabaseCellSpec::Bool(true)),
                (
                    "col-due".into(),
                    DatabaseCellSpec::Integer(1_773_532_800_000),
                ),
            ]),
        );

        page.add_block(
            &db_id,
            BlockSpec::Database(DatabaseSpec {
                title: "Q1 Release Roadmap".into(),
                columns: vec![
                    DatabaseColumnSpec {
                        id: "title".into(),
                        column_type: "title".into(),
                        name: "Task".into(),
                        data: json!({}),
                    },
                    DatabaseColumnSpec {
                        id: "col-status".into(),
                        column_type: "select".into(),
                        name: "Status".into(),
                        data: json!({
                            "options": [
                                { "id": "opt-todo", "value": "Todo", "color": "var(--affine-tag-blue)" },
                                { "id": "opt-doing", "value": "In Progress", "color": "var(--affine-tag-orange)" },
                                { "id": "opt-done", "value": "Done", "color": "var(--affine-tag-green)" }
                            ]
                        }),
                    },
                    DatabaseColumnSpec {
                        id: "col-tags".into(),
                        column_type: "multi-select".into(),
                        name: "Tags".into(),
                        data: json!({
                            "options": [
                                { "id": "tag-ui", "value": "UI", "color": "var(--affine-tag-purple)" },
                                { "id": "tag-rust", "value": "Rust", "color": "var(--affine-tag-teal)" },
                                { "id": "tag-core", "value": "Core", "color": "var(--affine-tag-yellow)" }
                            ]
                        }),
                    },
                    DatabaseColumnSpec {
                        id: "col-budget".into(),
                        column_type: "number".into(),
                        name: "Budget".into(),
                        data: json!({ "format": "currencyUSD" }),
                    },
                    DatabaseColumnSpec {
                        id: "col-progress".into(),
                        column_type: "progress".into(),
                        name: "Progress".into(),
                        data: json!({}),
                    },
                    DatabaseColumnSpec {
                        id: "col-done".into(),
                        column_type: "checkbox".into(),
                        name: "Done".into(),
                        data: json!({}),
                    },
                    DatabaseColumnSpec {
                        id: "col-due".into(),
                        column_type: "date".into(),
                        name: "Start".into(),
                        data: json!({}),
                    },
                    DatabaseColumnSpec {
                        id: "col-end".into(),
                        column_type: "date".into(),
                        name: "End".into(),
                        data: json!({}),
                    },
                ],
                views: vec![
                    DatabaseViewSpec {
                        id: "v-table".into(),
                        name: "Table".into(),
                        mode: "table".into(),
                        raw: json!({
                            "columns": [
                                { "id": "title", "width": 220 },
                                { "id": "col-status", "width": 120 },
                                { "id": "col-tags", "width": 160 },
                                { "id": "col-budget", "width": 110 },
                                { "id": "col-progress", "width": 130 },
                                { "id": "col-done", "width": 80 }
                            ]
                        }),
                    },
                    DatabaseViewSpec {
                        id: "v-kanban".into(),
                        name: "Kanban".into(),
                        mode: "kanban".into(),
                        raw: json!({
                            "groupBy": {
                                "type": "groupBy",
                                "columnId": "col-status",
                                "name": "select"
                            },
                            "columns": [
                                { "id": "col-tags" },
                                { "id": "col-progress" },
                                { "id": "col-budget" },
                                { "id": "col-done" }
                            ]
                        }),
                    },
                    DatabaseViewSpec {
                        id: "v-cal".into(),
                        name: "Calendar".into(),
                        mode: "calendar".into(),
                        raw: json!({
                            "date": {
                                "startColumnId": "col-due",
                                "endColumnId": "col-end"
                            }
                        }),
                    },
                ]
                .into_iter()
                .chain(extra_overflow_views.then_some([
                    DatabaseViewSpec {
                        id: "v-roadmap".into(),
                        name: "Release Roadmap".into(),
                        mode: "table".into(),
                        raw: json!({}),
                    },
                    DatabaseViewSpec {
                        id: "v-backlog".into(),
                        name: "Sprint Backlog".into(),
                        mode: "table".into(),
                        raw: json!({}),
                    },
                    DatabaseViewSpec {
                        id: "v-triage".into(),
                        name: "QA Triage".into(),
                        mode: "table".into(),
                        raw: json!({}),
                    },
                ]).into_iter().flatten())
                .collect(),
                cells,
            }),
            Some("p-note"),
            None,
            10,
        )?;

        for (idx, (id, title)) in [
            ("row-1", "Column Schema & Type Switcher"),
            ("row-2", "Filter / Sort / Group Controls"),
            ("row-3", "Calendar Quick Add & Reschedule"),
        ]
        .into_iter()
        .enumerate()
        {
            page.add_block(
                id,
                BlockSpec::Paragraph {
                    paragraph_type: ParagraphType::Text,
                    text: title.into(),
                },
                Some(&db_id),
                None,
                20 + idx as u64,
            )?;
        }
    }
    Ok((state, db_id))
}

pub(super) fn render_db_visual_evidence(
    out_dir: &Path,
    prefix: &str,
    include_phone: bool,
) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;

    let views = [
        ("v-table", "table"),
        ("v-kanban", "kanban"),
        ("v-cal", "calendar"),
    ];

    for (theme, theme_name) in [
        (PlaygroundTheme::Light, "light"),
        (PlaygroundTheme::Dark, "dark"),
    ] {
        for (view_id, view_name) in views {
            let (state, db_id) = build_db_visual_doc(false)?;
            let session = start_headless_session(
                1280,
                860,
                PlaygroundOptions {
                    theme,
                    ..Default::default()
                },
            )?;
            session.view(|v, cx| {
                v.set_document(state, cx);
                v.set_database_active_view(&db_id, view_id, cx);
            })?;
            session.settle(120);
            let stem = format!("{prefix}-db-{view_name}-{theme_name}");
            save_session_png(&session, &out_dir.join(format!("{stem}.png")), &stem)?;
        }
    }

    if include_phone {
        for (view_id, view_name) in views {
            let (state, db_id) = build_db_visual_doc(false)?;
            let session = start_headless_session(
                390,
                844,
                PlaygroundOptions {
                    theme: PlaygroundTheme::Light,
                    form_factor: playground::FormFactor::Phone,
                    database_readonly: false,
                    ..Default::default()
                },
            )?;
            session.view(|v, cx| {
                v.set_document(state, cx);
                v.set_database_active_view(&db_id, view_id, cx);
            })?;
            session.settle(120);
            let stem = format!("{prefix}-db-phone-{view_name}-light");
            save_session_png(&session, &out_dir.join(format!("{stem}.png")), &stem)?;
        }
        for (theme, theme_name) in [
            (PlaygroundTheme::Light, "light"),
            (PlaygroundTheme::Dark, "dark"),
        ] {
            let (state, db_id) = build_db_visual_doc(true)?;
            let session = start_headless_session(
                390,
                844,
                PlaygroundOptions {
                    theme,
                    form_factor: playground::FormFactor::Phone,
                    database_readonly: false,
                    ..Default::default()
                },
            )?;
            session.view(|v, cx| {
                v.set_document(state, cx);
                v.set_database_active_view(&db_id, "v-roadmap", cx);
            })?;
            session.settle(120);
            let stem = format!("{prefix}-db-phone-tabs-overflow-{theme_name}");
            save_session_png(&session, &out_dir.join(format!("{stem}.png")), &stem)?;
        }
    }

    Ok(())
}
