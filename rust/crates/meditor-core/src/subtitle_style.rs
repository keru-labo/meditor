//! Caption styling shared by preview and export, with project -> speaker -> subtitle inheritance.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleStyle {
    pub font_family: String,
    pub font_size: u16,
    pub text_color: [u8; 3],
    pub outline_color: [u8; 3],
    pub outline_width: u8,
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            font_family: "Arial".into(),
            font_size: 24,
            text_color: [255, 255, 255],
            outline_color: [16, 16, 16],
            outline_width: 2,
        }
    }
}

pub fn validate_font_family(family: &str) -> Result<()> {
    ensure!(
        !family.is_empty()
            && family.trim() == family
            && family.chars().count() <= 128
            && !family
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, ',' | '{' | '}' | '\\')),
        "有効なフォント名を入力してください"
    );
    Ok(())
}

impl SubtitleStyle {
    pub fn validate(&self) -> Result<()> {
        validate_font_family(&self.font_family)?;
        ensure!(
            (8..=96).contains(&self.font_size),
            "字幕の文字サイズは 8〜96 で指定してください"
        );
        ensure!(
            self.outline_width <= 12,
            "字幕の縁取りは 0〜12 で指定してください"
        );
        Ok(())
    }

    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleBackground {
    pub color: [u8; 3],
    /// Opacity: `0` = fully transparent, `255` = fully opaque.
    pub alpha: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleStylePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_color: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline_color: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline_width: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<SubtitleBackground>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub clear_background: bool,
    /// ASS alignment 1..=9 (default 2 = bottom-center).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alignment: Option<u8>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl SubtitleStylePatch {
    pub fn is_empty(&self) -> bool {
        self.font_family.is_none()
            && self.font_size.is_none()
            && self.text_color.is_none()
            && self.outline_color.is_none()
            && self.outline_width.is_none()
            && self.background.is_none()
            && !self.clear_background
            && self.alignment.is_none()
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(family) = &self.font_family {
            validate_font_family(family)?;
        }
        if let Some(size) = self.font_size {
            ensure!(
                (8..=96).contains(&size),
                "字幕の文字サイズは 8〜96 で指定してください"
            );
        }
        if let Some(width) = self.outline_width {
            ensure!(width <= 12, "字幕の縁取りは 0〜12 で指定してください");
        }
        if let Some(alignment) = self.alignment {
            ensure!(
                (1..=9).contains(&alignment),
                "字幕の配置は ASS alignment 1〜9 で指定してください"
            );
        }
        Ok(())
    }

    pub fn merge_from(&mut self, next: &Self) {
        if let Some(family) = &next.font_family {
            self.font_family = Some(family.clone());
        }
        if let Some(size) = next.font_size {
            self.font_size = Some(size);
        }
        if let Some(color) = next.text_color {
            self.text_color = Some(color);
        }
        if let Some(color) = next.outline_color {
            self.outline_color = Some(color);
        }
        if let Some(width) = next.outline_width {
            self.outline_width = Some(width);
        }
        if next.clear_background {
            self.background = None;
            self.clear_background = true;
        } else if let Some(bg) = next.background {
            self.background = Some(bg);
            self.clear_background = false;
        }
        if let Some(alignment) = next.alignment {
            self.alignment = Some(alignment);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSubtitleStyle {
    pub font_family: String,
    pub font_size: u16,
    pub text_color: [u8; 3],
    pub outline_color: [u8; 3],
    pub outline_width: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<SubtitleBackground>,
    /// ASS alignment 1..=9 (default 2 = bottom-center).
    pub alignment: u8,
}

impl From<&SubtitleStyle> for ResolvedSubtitleStyle {
    fn from(base: &SubtitleStyle) -> Self {
        Self {
            font_family: base.font_family.clone(),
            font_size: base.font_size,
            text_color: base.text_color,
            outline_color: base.outline_color,
            outline_width: base.outline_width,
            background: None,
            alignment: 2,
        }
    }
}

impl ResolvedSubtitleStyle {
    pub fn apply_patch(&mut self, patch: &SubtitleStylePatch) {
        if let Some(family) = &patch.font_family {
            self.font_family = family.clone();
        }
        if let Some(size) = patch.font_size {
            self.font_size = size;
        }
        if let Some(color) = patch.text_color {
            self.text_color = color;
        }
        if let Some(color) = patch.outline_color {
            self.outline_color = color;
        }
        if let Some(width) = patch.outline_width {
            self.outline_width = width;
        }
        if patch.clear_background {
            self.background = None;
        } else if let Some(bg) = patch.background {
            self.background = Some(bg);
        }
        if let Some(alignment) = patch.alignment {
            self.alignment = alignment;
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_font_family(&self.font_family)?;
        ensure!(
            (8..=96).contains(&self.font_size),
            "字幕の文字サイズは 8〜96 で指定してください"
        );
        ensure!(
            self.outline_width <= 12,
            "字幕の縁取りは 0〜12 で指定してください"
        );
        ensure!(
            (1..=9).contains(&self.alignment),
            "字幕の配置は ASS alignment 1〜9 で指定してください"
        );
        Ok(())
    }
}

/// Resolves subtitle style with inheritance: project base -> project patch -> speaker -> subtitle.
pub fn resolve_subtitle_style(
    project_base: &SubtitleStyle,
    project_extra: &SubtitleStylePatch,
    speaker_styles: &BTreeMap<String, SubtitleStylePatch>,
    subtitle_styles: &BTreeMap<String, SubtitleStylePatch>,
    speaker: &str,
    subtitle_id: &str,
) -> ResolvedSubtitleStyle {
    let mut resolved = ResolvedSubtitleStyle::from(project_base);
    resolved.apply_patch(project_extra);
    if !speaker.is_empty()
        && let Some(patch) = speaker_styles.get(speaker)
    {
        resolved.apply_patch(patch);
    }
    if let Some(patch) = subtitle_styles.get(subtitle_id) {
        resolved.apply_patch(patch);
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_project_to_speaker_to_subtitle_inheritance() {
        let base = SubtitleStyle {
            font_family: "Noto Sans JP".into(),
            font_size: 28,
            text_color: [255, 255, 255],
            outline_color: [0, 0, 0],
            outline_width: 2,
        };
        let project_extra = SubtitleStylePatch {
            background: Some(SubtitleBackground {
                color: [10, 10, 10],
                alpha: 128,
            }),
            ..Default::default()
        };
        let mut speaker_styles = BTreeMap::new();
        speaker_styles.insert(
            "話者A".to_owned(),
            SubtitleStylePatch {
                text_color: Some([255, 230, 0]),
                outline_width: Some(4),
                ..Default::default()
            },
        );
        let mut subtitle_styles = BTreeMap::new();
        subtitle_styles.insert(
            "sub_02".to_owned(),
            SubtitleStylePatch {
                font_size: Some(42),
                clear_background: true,
                alignment: Some(8),
                ..Default::default()
            },
        );

        let sub1 = resolve_subtitle_style(
            &base,
            &project_extra,
            &speaker_styles,
            &subtitle_styles,
            "話者A",
            "sub_01",
        );
        assert_eq!(sub1.font_family, "Noto Sans JP");
        assert_eq!(sub1.font_size, 28);
        assert_eq!(sub1.text_color, [255, 230, 0]);
        assert_eq!(sub1.outline_width, 4);
        assert_eq!(
            sub1.background,
            Some(SubtitleBackground {
                color: [10, 10, 10],
                alpha: 128
            })
        );
        assert_eq!(sub1.alignment, 2);

        let sub2 = resolve_subtitle_style(
            &base,
            &project_extra,
            &speaker_styles,
            &subtitle_styles,
            "話者A",
            "sub_02",
        );
        assert_eq!(sub2.text_color, [255, 230, 0]);
        assert_eq!(sub2.font_size, 42);
        assert_eq!(sub2.background, None);
        assert_eq!(sub2.alignment, 8);
    }

    #[test]
    fn validates_patch_bounds() {
        assert!(
            SubtitleStylePatch {
                alignment: Some(0),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SubtitleStylePatch {
                font_size: Some(97),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SubtitleStylePatch {
                outline_width: Some(13),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
}
