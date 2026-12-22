//! Deterministic inputs only. Neither the OS desktop nor the application
//! clock is sampled. A frame is materialized only when the capture gate polls.
use crate::{
    storage::{OcrResultInput, SaveScreenshotRequest, VisibleLink},
    usage::types::{UsageAppIdentity, UsageIdentity},
};
use image::{Rgb, RgbImage};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const PHRASES: &[&str] = &[
    "记录项目进展",
    "记录会议纪要",
    "记录本周安排",
    "记录工作计划",
    "更新开发环境",
    "本地搜索结果",
    "数据分析报告",
    "任务列表",
    "打开文件预览",
    "快速切换窗口",
    "系统设置",
    "阅读新闻",
    "讨论区最新回复",
    "文档编辑",
    "测试数据",
    "周末天气预报",
    "今天的风景真好",
    "一起去看海",
    "前方高能",
    "这个镜头好漂亮",
    "看这里看这里",
    "哈哈哈哈哈",
    "再来一次",
    "下一站出发",
    "fn render_frame",
    "const response",
    "release notes",
    "history search",
    "build completed",
    "project status",
    "review changes",
    "next steps",
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scenario {
    Work,
    Browse,
    Video,
    Danmaku,
    Switch,
    Idle,
    Mixed,
}

#[derive(Clone, Copy)]
pub struct Scene {
    pub window: u8,
    pub kind: Scenario,
    pub page: u64,
    state: u64,
}

impl Scenario {
    pub fn scene(self, ms: u64, seed: u64) -> Scene {
        use Scenario::*;
        let t = ms / 1000;
        let mode = match self {
            Mixed => [
                Work, Browse, Work, Switch, Video, Danmaku, Browse, Work, Idle,
            ][(t / 100 % 9) as usize],
            other => other,
        };
        let (kind, window, page, frame) = match mode {
            Work => {
                // Switching from editor to reference and back interspersed
                // with edits, scrolling, and a minute of still reading.
                let window = match t % 180 {
                    90..=113 => 1,
                    114..=128 => 2,
                    _ => 0,
                };
                (
                    Work,
                    window,
                    t / 180,
                    (t / 180) * 12 + (t % 180).min(120) / 12,
                )
            }
            Browse => (Browse, 3, t / 48, t / 8),
            Video | Danmaku => (mode, 4, t / 300, ms / 40),
            Switch => {
                // Some windows disappear before the stabilization poll.
                let i = match ms % 8000 {
                    0..=499 => 0,
                    500..=1999 => 1,
                    2000..=3999 => 2,
                    4000..=4499 => 3,
                    4500..=5999 => 4,
                    _ => 5,
                };
                (
                    [Work, Browse, Work, Video, Browse, Work][i],
                    [0, 3, 2, 4, 3, 1][i],
                    t / 8,
                    ms / 500,
                )
            }
            Idle => (Idle, 5, 0, 0),
            Mixed => unreachable!(),
        };
        // Video and danmaku deliberately share the same base frames.
        Scene {
            window,
            kind,
            page,
            state: mix(seed ^ frame ^ ((window as u64) << 48)),
        }
    }
}

pub fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

impl Scene {
    fn app(self) -> &'static str {
        [
            "editor.exe",
            "document.exe",
            "terminal.exe",
            "browser.exe",
            "player.exe",
            "desktop.exe",
        ][self.window as usize]
    }
    fn title(self) -> String {
        format!("Synthetic {:?} page {}", self.kind, self.page)
    }
    fn url(self) -> Option<String> {
        (self.kind == Scenario::Browse)
            .then(|| format!("https://example.invalid/read/{}", self.page))
    }
    pub fn identity(self) -> Option<Arc<UsageIdentity>> {
        (self.kind != Scenario::Idle).then(|| {
            Arc::new(UsageIdentity {
                app: Arc::new(UsageAppIdentity {
                    process_name: self.app().into(),
                    name: self.app().into(),
                    process_path: format!("synthetic/{}", self.app()),
                    icon: None,
                }),
                title: self.title(),
                url: self.url(),
                category: format!("{:?}", self.kind),
            })
        })
    }
    pub fn request(self, hash: String, ms: u64) -> SaveScreenshotRequest {
        SaveScreenshotRequest {
            image_data: String::new(),
            image_hash: hash,
            width: WIDTH as i32,
            height: HEIGHT as i32,
            process_name: Some(self.app().into()),
            window_title: Some(self.title()),
            source: Some("capture".into()),
            page_icon: None,
            page_url: self.url(),
            visible_links: self.url().map(|url| {
                (0..12)
                    .map(|i| VisibleLink {
                        text: format!("Article {}-{i}", self.page),
                        url: format!("{url}/{i}"),
                    })
                    .collect()
            }),
            metadata: Some(
                serde_json::json!({"monitor":{"width":WIDTH,"height":HEIGHT},"timestamp_ms":ms}),
            ),
            ocr_results: None,
        }
    }
    pub fn rows(self) -> Vec<OcrResultInput> {
        use Scenario::*;
        let density = match self.kind {
            Idle => 4,
            Work => 45 + self.state % 29,
            Browse => 72 + self.state % 42,
            Video => 3 + self.state % 6,
            Danmaku => 106 + self.state % 43,
            _ => unreachable!(),
        };
        (0..density)
            .map(|i| {
                let v = mix(self.state ^ i);
                let (x, y, text) = match self.kind {
                    Video => (
                        365 + (i % 2) * 300,
                        680 + (i / 2) * 24,
                        format!("{} {}", PHRASES[16 + (v % 8) as usize], v % 100),
                    ),
                    Danmaku => (
                        v % 1030,
                        20 + (i % 30) * 24,
                        if i % 3 == 0 {
                            PHRASES[16 + (v % 8) as usize].to_string()
                        } else {
                            format!(
                                "{} {} {}",
                                PHRASES[(v % 24) as usize],
                                PHRASES[16 + (mix(v) % 8) as usize],
                                v % 10000
                            )
                        },
                    ),
                    _ => {
                        let n = if self.kind == Work && i % 4 != 0 {
                            mix(i + self.page)
                        } else {
                            v
                        };
                        (
                            46 + i % 4 * 304,
                            64 + (i / 4) * 24,
                            format!(
                                "{} {} {:04}",
                                PHRASES[(n % 32) as usize],
                                PHRASES[(mix(n) % 32) as usize],
                                n % 10000
                            ),
                        )
                    }
                };
                let text = if i == 0 {
                    format!("记录 {:08x}", self.state as u32)
                } else {
                    text
                };
                let (x, y) = (x as f64, y as f64);
                OcrResultInput {
                    text,
                    confidence: 0.94,
                    text_layout: None,
                    box_coords: vec![
                        vec![x, y],
                        vec![x + 218., y],
                        vec![x + 218., y + 18.],
                        vec![x, y + 18.],
                    ],
                }
            })
            .collect()
    }
    pub fn frame(self, rows: &[OcrResultInput]) -> RgbImage {
        use Scenario::*;
        let video = matches!(self.kind, Video | Danmaku);
        let mut frame = RgbImage::from_pixel(WIDTH, HEIGHT, Rgb([238, 241, 246]));
        // A moving, textured background for video. Documents have stable
        // margins and high-contrast strokes, news pages include illustrations.
        let stride = WIDTH as usize * 3;
        let raw = frame.as_mut();
        for y in 0..HEIGHT as usize {
            for x in (0..WIDTH as usize).step_by(16) {
                let code = mix(self.state ^ ((x / 16 + y / 16 * 80) as u64));
                let color = if video || (self.kind == Browse && (300..570).contains(&y) && x > 610)
                {
                    [
                        (code % 188 + 28) as u8,
                        ((code >> 8) % 174 + 40) as u8,
                        ((code >> 16) % 170 + 44) as u8,
                    ]
                } else if y < 40 || x < 32 {
                    [27, 47, 68]
                } else if self.kind == Work && self.window == 2 {
                    [34, 42, 51]
                } else if self.kind == Work
                    && (80..620).contains(&y)
                    && x >= 912
                    && (self.state % 4) != 0
                {
                    // A side panel opens, scrolls and closes while editing.
                    let shade = 94 + (mix(self.state ^ (y / 48) as u64) % 124) as u8;
                    [shade, shade + 9, shade + 18]
                } else if self.kind == Work && y / 40 == (self.state % 16 + 1) as usize {
                    [168, 202, 231]
                } else {
                    continue;
                };
                let start = y * stride + x * 3;
                for pixel in raw[start..start + 48].chunks_exact_mut(3) {
                    pixel.copy_from_slice(&color);
                }
            }
        }
        for (i, row) in rows.iter().enumerate() {
            let x = row.box_coords[0][0] as usize;
            let y = row.box_coords[0][1] as usize;
            let color = if video || self.window == 2 {
                [250, 251, 248]
            } else {
                [36, 47, 59]
            };
            let width = 84 + (mix(self.state.wrapping_add(i as u64)) % 133) as usize;
            for dy in 0..14 {
                let mut bits = mix(self.state ^ (y + dy) as u64);
                for dx in 0..width {
                    if dx % 10 == 0 {
                        bits = mix(bits);
                    }
                    if dx % 10 < 8 && (bits >> (dx % 10)) & 1 != 0 {
                        let offset = (y + dy) * stride + 3 * (x + dx);
                        raw[offset..offset + 3].copy_from_slice(&color);
                    }
                }
            }
        }
        frame
    }
}

#[test]
fn video_pair_shares_frames_but_not_text_pressure() {
    let plain = Scenario::Video.scene(50_000, 17);
    let dense = Scenario::Danmaku.scene(50_000, 17);
    assert_eq!(plain.frame(&[]), dense.frame(&[]));
    assert!(dense.rows().len() > 10 * plain.rows().len());
    assert_eq!(
        Scenario::Idle.scene(0, 42).state,
        Scenario::Idle.scene(900_000, 42).state
    );
}
