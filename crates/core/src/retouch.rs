use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RetouchMethod {
    Telea,
    NavierStokes,
}

impl RetouchMethod {
    pub fn label(self) -> &'static str {
        match self {
            Self::Telea => "Telea",
            Self::NavierStokes => "Navier-Stokes",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct RetouchPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RetouchStroke {
    pub points: Vec<RetouchPoint>,
    pub brush_size: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RetouchRequest {
    pub source_path: PathBuf,
    pub destination_path: PathBuf,
    pub strokes: Vec<RetouchStroke>,
    pub inpaint_radius: f64,
    pub method: RetouchMethod,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetouchResult {
    pub output_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub has_alpha: bool,
}

pub trait InpaintingEngine {
    fn inpaint(&self, request: &RetouchRequest) -> Result<RetouchResult, String>;
}
