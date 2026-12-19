use crate::{backend::Provider, prop_review::Review};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Research,
    Plan,
    Implement,
    Verify,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Research => "調査",
            Self::Plan => "計画",
            Self::Implement => "実装",
            Self::Verify => "検証",
        }
    }
    fn next(self) -> Self {
        match self {
            Self::Research => Self::Plan,
            Self::Plan => Self::Implement,
            Self::Implement => Self::Verify,
            Self::Verify => Self::Research,
        }
    }
}

#[derive(Default)]
pub struct Assignments([Option<Provider>; 4]);

pub struct Handoff {
    pub stage: Stage,
    pub target: Provider,
    pub include: [bool; 4],
    pub cwd: PathBuf,
    pub source: Option<(String, usize)>,
    proposal: String,
    version: String,
}

impl Handoff {
    pub fn new(
        review: &Review,
        root: &Path,
        source: Option<(String, usize)>,
        previous: &str,
        current: Provider,
        owners: &Assignments,
    ) -> io::Result<Self> {
        if review.all_rejected() {
            return Err(io::Error::other("全項目却下のため引き継げません"));
        }
        let stage = if !review.approved() {
            Stage::Plan
        } else {
            match previous {
                "調査" => Stage::Plan,
                "実装" => Stage::Verify,
                "検証" | "計画" => Stage::Implement,
                _ => Stage::Research,
            }
        };
        Ok(Self {
            stage,
            target: owners.0[stage as usize].unwrap_or(current),
            include: [false; 4],
            cwd: std::env::current_dir()?,
            source,
            proposal: review.name.clone(),
            version: review.fingerprint(root, "")?,
        })
    }
    pub fn advance(&mut self, current: Provider, owners: &Assignments) {
        self.stage = self.stage.next();
        self.target = owners.0[self.stage as usize].unwrap_or(current);
    }
    pub fn assign(&mut self, owners: &mut Assignments) {
        // 再開して相互参照できる接続先だけを引き継ぎに使う。
        self.target = if self.target == Provider::Fx {
            Provider::Pi
        } else {
            Provider::Fx
        };
        owners.0[self.stage as usize] = Some(self.target);
    }
    pub fn prompt(
        &self,
        review: &Review,
        root: &Path,
        diff: Option<&str>,
        result: Option<&str>,
    ) -> io::Result<String> {
        if self.cwd != std::env::current_dir()?
            || self.proposal != review.name
            || review.fingerprint(root, "")? != self.version
        {
            return Err(io::Error::other("提案の版または作業場所が変わりました"));
        }
        let instruction = match self.stage {
            Stage::Research => "調査: 変更せず、調査結果を報告してください。",
            Stage::Plan => {
                "計画: 実装せず、承認事項を維持し、却下を除き、指摘を反映した新しい未承認の提案を作成してください。既存の提案や判定は上書きせず、prop-review-tmp/review.<一意な番号>/proposal.txt に各項目を1行、次行に Approval/Comment: を空欄で記し、項目間は空行にしてください。title.txt には3〜5語の題名を書いてください。ファイルを書けない場合は提案を本文に示してください。"
            }
            Stage::Implement => {
                if !review.approved() || !self.include[1] {
                    return Err(io::Error::other(
                        "実装には全項目の承認と判定の選択が必要です",
                    ));
                }
                "実装: 以下の承認範囲だけを実装してください。"
            }
            Stage::Verify => "検証: 修正せず、確認方法・結果と未確認事項を報告してください。",
        };
        let mut text = instruction.to_owned();
        if self.include[0] {
            text.push_str(&format!(
                "\n\n元の依頼:\n{}",
                review.original_request(root)?
            ));
        }
        if self.include[1] {
            let decisions = review.decisions()?;
            text.push_str(&format!(
                "\n\n提案 {} · 版 {}\n{decisions}",
                self.proposal, self.version
            ));
        }
        for (include, label, value) in [
            (self.include[2], "ターン中の差分（同時編集を含む）", diff),
            (self.include[3], "確認結果", result),
        ] {
            if include {
                let value = value
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| io::Error::other(format!("{label}がありません")))?;
                text.push_str(&format!("\n\n{label}:\n{value}"));
            }
        }
        Ok(text)
    }
}
