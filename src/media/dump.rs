//! Video as a file (Annex B), for `--dump`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};

use super::bitstream::write_annex_b;
use super::video::VideoFrame;

/// Does nothing without a path.
pub struct Dump {
    file: Option<BufWriter<File>>,
    codec_data: Vec<u8>,
}

impl Dump {
    pub fn create(path: Option<&Path>) -> Result<Self> {
        let create = |p: &Path| {
            File::create(p)
                .map(BufWriter::new)
                .with_context(|| format!("cannot create {}", p.display()))
        };
        Ok(Self {
            file: path.map(create).transpose()?,
            codec_data: Vec::new(),
        })
    }

    /// Write the frame if it is `wanted`; its codec data count in any case.
    pub fn frame(&mut self, frame: &VideoFrame, wanted: bool) -> Result<()> {
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        if let Some(codec_data) = &frame.codec_data {
            self.codec_data.clone_from(codec_data);
        }
        if wanted {
            write_annex_b(file, &self.codec_data, frame)?;
        }
        Ok(())
    }

    /// Write out what is left.
    pub fn finish(self) -> Result<()> {
        if let Some(mut file) = self.file {
            file.flush()?;
        }
        Ok(())
    }
}
