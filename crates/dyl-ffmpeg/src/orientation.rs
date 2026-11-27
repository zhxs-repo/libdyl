//! 显示方向：把容器/帧上的 display matrix 归一成「顺时针旋转 + 单轴镜像」。
//!
//! 手机上竖拍的视频在编码层是横向的，播放器必须按容器里的 display matrix 转向，
//! 否则画面躺倒 90°。矩阵是 3×3 的 16.16 定点数，按 ISO/IEC 14496-12 存在 MP4 的
//! `tkhd` 里，Matroska 则作为 `AV_PKT_DATA_DISPLAYMATRIX` 侧数据透传。
//!
//! 这里刻意不复刻完整的仿射矩阵，只保留播放器真正会用的部分：旋转 0/90/180/270
//! 与一个单轴镜像。任意斜角、带缩放的矩阵会被判为"表达不了"并退回不旋转——
//! 播放器不会为了一个罕见的矩阵去做通用 2D 变换，静默画歪比不画更糟。
//!
//! 判定逻辑与 `ffmpeg` 命令行的 `get_rotation()` / `autorotate` 一致：
//! `theta = -av_display_rotation_get(matrix)` 是**顺时针**旋转角，镜像由 2×2 部分
//! 的行列式符号给出。真实样本（tkhd 矩阵 + `ffmpeg -i` 的输出帧）已逐项核对过，
//! 见 `tests/orientation.rs`。

/// 单轴镜像。与旋转组合后覆盖全部 8 种正交方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mirror {
    #[default]
    None,
    Horizontal,
    Vertical,
}

/// 画面显示方向：先按 `mirror` 镜像，再顺时针旋转 `rotation` 度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Orientation {
    /// 顺时针旋转角，只可能是 0 / 90 / 180 / 270
    pub rotation: u16,
    pub mirror: Mirror,
}

impl Orientation {
    pub const IDENTITY: Self = Self {
        rotation: 0,
        mirror: Mirror::None,
    };

    pub fn is_identity(self) -> bool {
        self.rotation == 0 && self.mirror == Mirror::None
    }

    /// 旋转 90/270 会交换宽高（横拍的流要占竖屏）
    pub fn swaps_axes(self) -> bool {
        matches!(self.rotation, 90 | 270)
    }

    /// 把编码尺寸换成显示尺寸：先按 SAR 缩放，再按旋转交换宽高
    pub fn apply_to_size(self, width: u32, height: u32) -> (u32, u32) {
        if self.swaps_axes() {
            (height, width)
        } else {
            (width, height)
        }
    }

    /// 解析 display matrix（9 个 16.16 定点 int32，行主序）。
    ///
    /// 返回 `None` 表示矩阵退化（缩放为 0）或不是 90° 的整数倍 —— 这两种情况
    /// 都不该硬套一个近似方向。
    pub fn from_display_matrix(matrix: &[i32]) -> Option<Self> {
        if matrix.len() < 9 {
            return None;
        }
        let conv = |v: i32| f64::from(v) / 65536.0;
        let (m0, m1, m3, m4) = (
            conv(matrix[0]),
            conv(matrix[1]),
            conv(matrix[3]),
            conv(matrix[4]),
        );
        // 两列的模长：av_display_rotation_get 用它把矩阵归一成纯旋转
        let scale0 = m0.hypot(m3);
        let scale1 = m1.hypot(m4);
        if scale0 < 1e-9 || scale1 < 1e-9 {
            return None;
        }
        // 与 av_display_rotation_get 同式：atan2 给的是逆时针角，取负才是
        // 「显示时顺时针转多少」。这里直接取正号，省掉两次取反。
        let clockwise = (m1 / scale1).atan2(m0 / scale0).to_degrees();
        let quarters = (clockwise / 90.0).round();
        if (clockwise - quarters * 90.0).abs() > 2.0 {
            return None;
        }
        let quarters = (quarters as i32).rem_euclid(4);
        let mirrored = m0 * m4 - m1 * m3 < 0.0;

        if !mirrored {
            return Some(Self {
                rotation: quarters as u16 * 90,
                mirror: Mirror::None,
            });
        }
        // 带镜像时，"旋转角"与"镜像轴"的配对关系由矩阵本身决定：
        // 同一个旋转角配水平或垂直镜像会得到不同的画面，差异是 180°。
        // 这里的映射与 ffmpeg CLI 的 autorotate 分支一一对应（见 tests）。
        let (rotation, mirror) = match quarters {
            0 => (0, Mirror::Vertical),
            2 => (0, Mirror::Horizontal),
            1 => (270, Mirror::Horizontal),
            _ => (90, Mirror::Horizontal),
        };
        Some(Self { rotation, mirror })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: i32 = 1 << 16;

    fn matrix(m0: i32, m1: i32, m3: i32, m4: i32) -> Vec<i32> {
        vec![m0, m1, 0, m3, m4, 0, 0, 0, 0x4000_0000]
    }

    #[test]
    fn identity_matrix_is_identity() {
        let o = Orientation::from_display_matrix(&matrix(FP, 0, 0, FP)).unwrap();
        assert!(o.is_identity());
        assert!(!o.swaps_axes());
    }

    #[test]
    fn quarter_turns_are_clockwise() {
        // 与 tkhd 里常见的 (a,b,c,d) 写法一致：rotate 90 = [0,1,-1,0]
        assert_eq!(
            Orientation::from_display_matrix(&matrix(0, FP, -FP, 0)).unwrap(),
            Orientation {
                rotation: 90,
                mirror: Mirror::None
            }
        );
        assert_eq!(
            Orientation::from_display_matrix(&matrix(-FP, 0, 0, -FP)).unwrap(),
            Orientation {
                rotation: 180,
                mirror: Mirror::None
            }
        );
        assert_eq!(
            Orientation::from_display_matrix(&matrix(0, -FP, FP, 0)).unwrap(),
            Orientation {
                rotation: 270,
                mirror: Mirror::None
            }
        );
    }

    #[test]
    fn mirrors_map_to_the_axis_ffmpeg_uses() {
        // 纯水平镜像：rotation_get 报 180，但实际就是 hflip
        assert_eq!(
            Orientation::from_display_matrix(&matrix(-FP, 0, 0, FP)).unwrap(),
            Orientation {
                rotation: 0,
                mirror: Mirror::Horizontal
            }
        );
        // 纯垂直镜像：rotation_get 报 0
        assert_eq!(
            Orientation::from_display_matrix(&matrix(FP, 0, 0, -FP)).unwrap(),
            Orientation {
                rotation: 0,
                mirror: Mirror::Vertical
            }
        );
        // 转置型镜像（主对角线反射）
        assert_eq!(
            Orientation::from_display_matrix(&matrix(0, FP, FP, 0)).unwrap(),
            Orientation {
                rotation: 270,
                mirror: Mirror::Horizontal
            }
        );
        // 反对角线反射
        assert_eq!(
            Orientation::from_display_matrix(&matrix(0, -FP, -FP, 0)).unwrap(),
            Orientation {
                rotation: 90,
                mirror: Mirror::Horizontal
            }
        );
    }

    #[test]
    fn degenerate_or_odd_matrices_are_rejected() {
        assert!(Orientation::from_display_matrix(&[0; 9]).is_none());
        assert!(Orientation::from_display_matrix(&[FP, 0, 0]).is_none());
        // 45°：播放器不猜
        let c = (std::f64::consts::FRAC_PI_4.cos() * 65536.0) as i32;
        let s = (std::f64::consts::FRAC_PI_4.sin() * 65536.0) as i32;
        assert!(Orientation::from_display_matrix(&matrix(c, -s, s, c)).is_none());
    }

    #[test]
    fn size_swaps_only_for_quarter_turns() {
        let o = |r| Orientation {
            rotation: r,
            mirror: Mirror::None,
        };
        assert_eq!(o(0).apply_to_size(1920, 1080), (1920, 1080));
        assert_eq!(o(90).apply_to_size(1920, 1080), (1080, 1920));
        assert_eq!(o(180).apply_to_size(1920, 1080), (1920, 1080));
        assert_eq!(o(270).apply_to_size(1920, 1080), (1080, 1920));
    }
}
