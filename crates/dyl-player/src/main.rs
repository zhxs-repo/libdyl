//! Dyl 桌面壳 — winit + wgpu + egui host compositor。
//!
//! 用法：
//!   dyl-player <视频> [--subtitle <字幕>] [--danmaku <弹幕>] [--no-play]

mod app;
mod gpu;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use dyl_render::Upscaler;
use tracing_subscriber::EnvFilter;
use winit::event_loop::EventLoop;

struct Args {
    video: Option<PathBuf>,
    subtitle: Option<PathBuf>,
    danmaku: Option<PathBuf>,
    autoplay: bool,
    /// 上采样器选择
    upscaler: Upscaler,
    /// HDR→SDR 时内容峰值落到的亮度（nit，相对 SDR 白 100）
    hdr_peak_nits: f32,
}

fn main() -> ExitCode {
    init_logging();

    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("dyl-player: {error}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    let event_loop = match EventLoop::<app::UserEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            eprintln!("dyl-player: create event loop: {error}");
            return ExitCode::FAILURE;
        }
    };
    let proxy = event_loop.create_proxy();

    let startup = app::Startup {
        video: args.video,
        subtitle: args.subtitle,
        danmaku: args.danmaku,
        autoplay: args.autoplay,
        upscaler: args.upscaler,
        hdr_peak_nits: args.hdr_peak_nits,
    };
    let mut app = match app::App::new(startup, proxy) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("dyl-player: {error}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(error) = event_loop.run_app(&mut app) {
        eprintln!("dyl-player: event loop: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,dyl_player=debug"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .try_init();
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Option<Args>, String> {
    let mut parsed = Args {
        video: None,
        subtitle: None,
        danmaku: None,
        autoplay: true,
        upscaler: Upscaler::Off,
        hdr_peak_nits: 85.0,
    };
    let mut args = args.peekable();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--no-play" => parsed.autoplay = false,
            "--upscale" => {
                let value = expect_value(&mut args, "--upscale")?;
                parsed.upscaler = match value.as_str() {
                    "fsr1" => Upscaler::Fsr1,
                    "sgsr1" => Upscaler::Sgsr1,
                    "off" | "none" => Upscaler::Off,
                    other => {
                        return Err(format!("--upscale 只接受 fsr1 / sgsr1 / off，收到 {other}"))
                    }
                };
            }
            "--hdr-peak" => {
                let value = expect_value(&mut args, "--hdr-peak")?;
                let nits: f32 = value
                    .parse()
                    .map_err(|_| format!("--hdr-peak 需要一个数字（nit），收到 {value}"))?;
                parsed.hdr_peak_nits = nits;
            }
            "--subtitle" => {
                parsed.subtitle = Some(PathBuf::from(expect_value(&mut args, "--subtitle")?));
            }
            "--danmaku" => {
                parsed.danmaku = Some(PathBuf::from(expect_value(&mut args, "--danmaku")?));
            }
            other if other.starts_with('-') => {
                return Err(format!("未知选项: {other}"));
            }
            other => {
                if parsed.video.is_some() {
                    return Err("一次只能指定一个视频文件".to_string());
                }
                parsed.video = Some(PathBuf::from(other));
            }
        }
    }

    Ok(Some(parsed))
}

fn expect_value(args: &mut impl Iterator<Item = String>, option: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("{option} 需要一个路径参数"))
}

fn print_usage() {
    println!(
        "用法: dyl-player [选项] [视频路径]\n\
         \n\
         选项:\n\
           --subtitle <路径>   加载外挂字幕 (SRT/ASS/SSA)\n\
           --danmaku <路径>    加载 B 站 XML 弹幕\n\
           --no-play           加载完成后不自动播放\n\
           --upscale fsr1|sgsr1|off  上采样器（fsr1 = EASU + RCAS，sgsr1 = 边沿自适应，默认 off）\n\
           --hdr-peak <nit>    PQ 内容峰值落到的电平（默认 85，100 = 顶到白）\n\
           -h, --help          显示帮助\n\
         \n\
         窗口快捷键: 空格 播放/暂停 · ←/→ 快退/快进 5s · F 全屏 · M 静音 · H 帮助 · Esc 退出"
    );
}
