//! Runs the mcp-editing Gherkin feature against the meditor-core proposal and review APIs.

use anyhow::{Context, Result, bail, ensure};
use gherkin::{Feature, GherkinEnv, Scenario, Step, StepType};
use meditor_playback::{
    history::Edit,
    human_review::{AcceptOutcome, HumanReviewController},
    project::{Caption, Project, SECOND},
    proposal::{
        AnnotationId, AnnotationStatus, AnnotationTarget, EditingSession, McpProposalService,
        ProposalError, ProposalId, ProposalStatus, ProposeEditsRequest, RevisionNumber,
        VerificationCheckResult, VerificationStatus,
    },
};
use regex::Regex;
use serde_json::json;
use std::collections::BTreeMap;

const FEATURE: &str = "docs/features/mcp-editing.feature";
const DURATION: i64 = 60 * SECOND;
const SUBTITLE_ID: &str = "sub_104";

const PLANNED: [(&str, usize); 8] = [
    (
        "プレビューの字幕注釈から発話立ち上がりを計測して修正提案を確定する",
        1,
    ),
    (
        "波形区間選択の注釈から音割れを計測してゲイン調整を検証する",
        1,
    ),
    (
        "目標 LUFS に合わせて音量をノーマライズし再計測で一致を確認する",
        1,
    ),
    ("微調整バーで字幕の表示時刻を直接操作して作業履歴に残す", 2),
    (
        "外部エージェントが MCP 経由で実況動画の構成と処理を編集提案する",
        4,
    ),
    (
        "編集提案に含まれる操作の一部が検証に失敗した場合は編集版を変更しない",
        1,
    ),
    (
        "未許可のデータ種別に対する知覚ツール呼び出しを POLICY_DENIED で遮断する",
        1,
    ),
    (
        "文字起こし・話者識別と音声分離を PC 内で実行し生メディアを外部へ送らない",
        1,
    ),
];

#[test]
fn mcp_bdd() -> Result<()> {
    let source = include_str!("../../docs/features/mcp-editing.feature");
    let feature = Feature::parse(source, GherkinEnv::default()).context(FEATURE)?;
    let placeholder = Regex::new(r"<[^\s<>]+>")?;
    let mut planned = BTreeMap::new();
    let mut executed = 0;
    let mut failures = Vec::new();

    let scenarios = feature
        .scenarios
        .iter()
        .map(|scenario| (scenario, None))
        .chain(feature.rules.iter().flat_map(|rule| {
            rule.scenarios
                .iter()
                .map(move |scenario| (scenario, Some(rule)))
        }));

    for (scenario, rule) in scenarios {
        let mut tags = feature
            .tags
            .iter()
            .chain(&scenario.tags)
            .chain(rule.into_iter().flat_map(|rule| &rule.tags));
        let is_planned = tags.any(|tag| tag == "planned");
        let backgrounds = feature
            .background
            .iter()
            .chain(rule.and_then(|rule| rule.background.as_ref()));
        let steps: Vec<&Step> = backgrounds
            .flat_map(|background| &background.steps)
            .chain(&scenario.steps)
            .collect();

        for case in scenario_cases(scenario).with_context(|| Case::default().label(scenario))? {
            let label = case.label(scenario);
            if is_planned || case.planned {
                *planned.entry(scenario.name.as_str()).or_insert(0) += 1;
                println!("PLANNED {label}");
                continue;
            }

            match run_case(&steps, &case, &placeholder) {
                Ok(()) => println!("PASS {label}"),
                Err(error) => failures.push(format!("{label}: {error:#}")),
            }
            executed += 1;
        }
    }

    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    ensure!(
        planned == BTreeMap::from(PLANNED),
        "unexpected @planned scenarios: {planned:?}"
    );
    ensure!(
        executed == 3,
        "expected 3 executable mcp-editing scenarios, executed {executed}"
    );
    Ok(())
}

#[derive(Default)]
struct Case<'a> {
    example: Option<(usize, usize)>,
    columns: &'a [String],
    values: &'a [String],
    planned: bool,
}

impl Case<'_> {
    fn label(&self, scenario: &Scenario) -> String {
        let mut label = format!("{FEATURE}:{}: {}", scenario.position.line, scenario.name);
        if let Some((line, row)) = self.example {
            label.push_str(&format!(" (Examples at line {line}, row {row})"));
        }
        label
    }
}

fn scenario_cases(scenario: &Scenario) -> Result<Vec<Case<'_>>> {
    if scenario.examples.is_empty() {
        return Ok(vec![Case::default()]);
    }

    let mut cases = Vec::new();
    for examples in &scenario.examples {
        let rows = &examples
            .table
            .as_ref()
            .context("Examples has no table")?
            .rows;
        let Some((columns, values)) = rows.split_first() else {
            bail!("Examples has no header");
        };
        ensure!(!values.is_empty(), "Examples has no rows");
        for (index, values) in values.iter().enumerate() {
            cases.push(Case {
                example: Some((examples.position.line, index + 1)),
                columns,
                values,
                planned: examples.tags.iter().any(|tag| tag == "planned"),
            });
        }
    }
    Ok(cases)
}

fn sample_session(caption_text: &str) -> Result<EditingSession> {
    let mut project = Project::new("recording.mp4".into(), Vec::new())?;
    project.captions.push(Caption {
        id: SUBTITLE_ID.into(),
        start_us: 12_500_000,
        end_us: 14_000_000,
        speaker: "話者A".into(),
        text: caption_text.into(),
    });
    Ok(EditingSession::new(project, DURATION))
}

fn stage_verified_caption_proposal(
    session: &mut EditingSession,
    new_text: &str,
) -> Result<ProposalId> {
    let mut mcp = McpProposalService::new(session);
    let base_revision = mcp.current_revision().number;
    let expected_digests = mcp.expected_digests_for(&[SUBTITLE_ID], &[]);
    let proposal_id = mcp
        .propose_edits(ProposeEditsRequest {
            base_revision,
            expected_digests,
            summary: format!("字幕を「{new_text}」へ更新"),
            rationale: "BDD シナリオ検証用の編集提案".into(),
            annotation_ids: Vec::new(),
            operations: vec![Edit::Caption {
                row: 0,
                id: SUBTITLE_ID.into(),
                speaker: "話者A".into(),
                text: new_text.into(),
            }],
        })?
        .id
        .clone();
    let evidence_id = mcp
        .record_verification(
            &proposal_id,
            VerificationStatus::Pass,
            vec![VerificationCheckResult {
                kind: "subtitle_check".into(),
                status: VerificationStatus::Pass,
                detail: "verified".into(),
                metrics: BTreeMap::new(),
            }],
            vec![12_500_000],
        )?
        .id
        .clone();
    let submitted = mcp.submit_proposal_for_review(
        &proposal_id,
        &evidence_id,
        "プレビューでご確認ください",
        vec![12_500_000],
    )?;
    ensure!(
        submitted.status == ProposalStatus::PendingReview,
        "proposal must be pending_review after submission"
    );
    Ok(proposal_id)
}

fn run_case(steps: &[&Step], case: &Case<'_>, placeholder: &Regex) -> Result<()> {
    ensure!(
        steps.iter().any(|step| step.ty == StepType::Then),
        "scenario has no expected outcome"
    );

    let mut session: Option<EditingSession> = None;
    let mut proposal_id: Option<ProposalId> = None;
    let mut last_error: Option<ProposalError> = None;
    let mut accept_outcome: Option<AcceptOutcome> = None;
    let mut mcp_tools: Option<&'static [&'static str]> = None;
    let mut last_annotation_id: Option<AnnotationId> = None;

    for step in steps {
        ensure!(
            step.table.is_none() && step.docstring.is_none(),
            "step arguments have no runner support at line {}",
            step.position.line
        );
        let text = placeholder.replace_all(&step.value, |captures: &regex::Captures<'_>| {
            let parameter = &captures[0];
            case.columns
                .iter()
                .zip(case.values)
                .find(|(column, _)| column.as_str() == &parameter[1..parameter.len() - 1])
                .map_or_else(|| parameter.to_owned(), |(_, value)| value.clone())
        });
        ensure!(
            !placeholder.is_match(&text),
            "unresolved Examples placeholder: {text}"
        );

        match text.as_ref() {
            "編集版 1 に字幕「ボス戦」があるプロジェクトがある" => {
                let s = sample_session("ボス戦")?;
                ensure!(
                    s.revision().number == RevisionNumber(1),
                    "initial revision must be 1"
                );
                session = Some(s);
            }
            "外部 AI エージェントが編集版 1 の参照状態トークンで字幕を「ボス戦開始」に変える編集提案を作成している" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                proposal_id = Some(stage_verified_caption_proposal(s, "ボス戦開始")?);
            }
            "制作者が同じ字幕を「ボス戦・前半」へ直接修正して編集版 2 を確定する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let applied = HumanReviewController::new(s).apply_direct_edit(Edit::Caption {
                    row: 0,
                    id: SUBTITLE_ID.into(),
                    speaker: "話者A".into(),
                    text: "ボス戦・前半".into(),
                })?;
                let (revision, _) = applied.context("direct edit produced no change")?;
                ensure!(
                    revision.number == RevisionNumber(2),
                    "direct edit must advance to revision 2"
                );
            }
            "編集版 1 を前提とした編集提案を承認しようとする" => {
                let s = session.as_mut().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                match HumanReviewController::new(s).accept_proposal(id) {
                    Ok(outcome) => accept_outcome = Some(outcome),
                    Err(error) => last_error = Some(error),
                }
            }
            "参照鮮度の不一致として STALE_REFERENCE が返される" => {
                let error = last_error
                    .as_ref()
                    .context("expected STALE_REFERENCE error")?;
                ensure!(
                    error.code() == "STALE_REFERENCE",
                    "expected STALE_REFERENCE, got {error}"
                );
                ensure!(
                    matches!(
                        error,
                        ProposalError::StaleReference {
                            expected_revision: RevisionNumber(1),
                            current_revision: RevisionNumber(2),
                            ..
                        }
                    ),
                    "unexpected STALE_REFERENCE payload: {error:?}"
                );
            }
            "編集版 2 の字幕「ボス戦・前半」は上書きされず保持される" => {
                let s = session.as_ref().context("session not initialized")?;
                ensure!(
                    s.revision().number == RevisionNumber(2),
                    "revision 2 must remain active"
                );
                ensure!(
                    s.project().captions[0].text == "ボス戦・前半",
                    "revision 2 caption text was overwritten"
                );
            }
            "検証済みで確認待ち状態にある編集提案がある" => {
                let mut s = sample_session("ボス戦")?;
                proposal_id = Some(stage_verified_caption_proposal(&mut s, "ボス戦開始")?);
                session = Some(s);
            }
            "MCP 層に公開されているツール一覧を確認する" => {
                mcp_tools = Some(McpProposalService::exposed_tools());
            }
            "編集提案を確定済み編集版へ昇格させる承認操作は MCP ツールに含まれない" =>
            {
                let tools = mcp_tools.context("MCP tools were not inspected")?;
                ensure!(!tools.is_empty(), "MCP tool list must not be empty");
                ensure!(
                    tools.contains(&"propose_edits")
                        && tools.contains(&"submit_proposal_for_review"),
                    "MCP tool list must expose proposal staging and review submission"
                );
                ensure!(
                    !tools.iter().any(|tool| tool.contains("accept")),
                    "MCP tool list must never expose accept: {tools:?}"
                );
            }
            "制作者がチェック用 UI の人間用承認経路からその編集提案を承認する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                accept_outcome = Some(HumanReviewController::new(s).accept_proposal(id)?);
            }
            "編集提案が新しい編集版として確定し、作業履歴に記録される" =>
            {
                let s = session.as_ref().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                let outcome = accept_outcome.as_ref().context("accept outcome missing")?;
                ensure!(
                    outcome.committed_revision.number == RevisionNumber(2),
                    "accepted proposal must create revision 2"
                );
                ensure!(
                    s.proposal(id).map(|proposal| proposal.status)
                        == Some(ProposalStatus::Accepted),
                    "proposal status must be accepted"
                );
                ensure!(
                    s.history().can_undo(),
                    "accepted proposal must be recorded in EditHistory"
                );
                ensure!(
                    s.project().captions[0].text == "ボス戦開始",
                    "accepted edit was not applied to project"
                );
            }
            "編集版 1 に対する確認待ちの編集提案がある" => {
                let mut s = sample_session("ボス戦")?;
                proposal_id = Some(stage_verified_caption_proposal(&mut s, "ボス戦開始")?);
                session = Some(s);
            }
            "制作者がその編集提案を「開始がまだ少し早い」という理由で却下する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                HumanReviewController::new(s).reject_proposal(id, "開始がまだ少し早い")?;
            }
            "編集提案の状態が却下済みになり、確定済みの編集版 1 は変更されない" =>
            {
                let s = session.as_ref().context("session not initialized")?;
                let id = proposal_id.as_ref().context("proposal not created")?;
                let proposal = s.proposal(id).context("proposal missing")?;
                ensure!(
                    proposal.status == ProposalStatus::Rejected
                        && proposal.reject_reason.as_deref() == Some("開始がまだ少し早い"),
                    "proposal must be rejected with the human reason"
                );
                ensure!(
                    s.revision().number == RevisionNumber(1)
                        && s.project().captions[0].text == "ボス戦"
                        && !s.history().can_undo(),
                    "rejecting a proposal must not modify revision 1"
                );
            }
            "制作者が同じ字幕を対象に「さらに 0.1 秒遅らせてほしい」と注釈を登録する" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let annotation_id = HumanReviewController::new(s)
                    .add_annotation(
                        AnnotationTarget::Subtitle {
                            subtitle_id: SUBTITLE_ID.into(),
                        },
                        "さらに 0.1 秒遅らせてほしい",
                        json!({
                            "subtitle_id": SUBTITLE_ID,
                            "text": "ボス戦",
                            "start_us": 12_500_000,
                        }),
                    )
                    .id
                    .clone();
                last_annotation_id = Some(annotation_id);
            }
            "新しい注釈が未解決状態で登録され、依頼内容と対象情報を取得できる" =>
            {
                let s = session.as_mut().context("session not initialized")?;
                let expected_id = last_annotation_id
                    .as_ref()
                    .context("annotation was not created")?;
                let mcp = McpProposalService::new(s);
                let open = mcp.read_annotations(true);
                let annotation = open
                    .iter()
                    .find(|item| item.id == *expected_id)
                    .context("new annotation not visible in open annotations")?;
                ensure!(
                    annotation.status == AnnotationStatus::Open,
                    "annotation must be open"
                );
                ensure!(
                    annotation.comment == "さらに 0.1 秒遅らせてほしい",
                    "annotation comment mismatch"
                );
                ensure!(
                    annotation.target
                        == AnnotationTarget::Subtitle {
                            subtitle_id: SUBTITLE_ID.into()
                        },
                    "annotation target mismatch"
                );
            }
            _ => bail!(
                "undefined Gherkin step at line {}: {text}",
                step.position.line
            ),
        }
    }

    Ok(())
}
