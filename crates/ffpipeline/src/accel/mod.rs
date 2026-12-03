pub mod amf;
pub mod cuda;
pub(crate) mod opencl;
pub mod qsv;
pub mod rkmpp;
pub mod vaapi;
pub mod video_toolbox;
pub mod vulkan;

use crate::frame_size::FrameSize;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LibplaceboPad {
    pub(crate) input: FrameSize,
    pub(crate) output: FrameSize,
}

impl LibplaceboPad {
    pub(crate) fn as_options(&self) -> String {
        // even, like pad=-1:-1
        let x = ((self.output.width - self.input.width) / 2) & !1;
        let y = ((self.output.height - self.input.height) / 2) & !1;
        format!(
            "w={}:h={}:pos_x={x}:pos_y={y}:pos_w={}:pos_h={}:fillcolor=black",
            self.output.width, self.output.height, self.input.width, self.input.height,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libplacebo_pad_offsets_snap_to_chroma_grid() {
        let pad = LibplaceboPad {
            input: FrameSize {
                width: 1278,
                height: 718,
            },
            output: FrameSize {
                width: 1920,
                height: 1080,
            },
        };
        assert_eq!(
            pad.as_options(),
            "w=1920:h=1080:pos_x=320:pos_y=180:pos_w=1278:pos_h=718:fillcolor=black"
        );
    }
}
