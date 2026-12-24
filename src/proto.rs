//! Minimal REAPI v2 + google.bytestream wire subset. SHA256; no Execute service.
use crate::Blob;
use anyhow::{Context, Result};
use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub struct Digest {
    #[prost(string, tag = "1")]
    pub hash: String,
    #[prost(int64, tag = "2")]
    pub size: i64,
}
impl From<&Blob> for Digest {
    fn from(b: &Blob) -> Self {
        Self {
            hash: b.hash.clone(),
            size: b.size as i64,
        }
    }
}
impl Digest {
    pub fn parse(d: Option<Self>) -> Result<Blob> {
        let d = d.context("missing digest")?;
        let b = Blob {
            hash: d.hash,
            size: d.size.try_into()?,
        };
        b.validate()?;
        Ok(b)
    }
}
#[derive(Clone, PartialEq, Message)]
pub struct Command {
    #[prost(string, repeated, tag = "1")]
    pub arguments: Vec<String>,
    #[prost(string, repeated, tag = "7")]
    pub output_paths: Vec<String>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Action {
    #[prost(message, optional, tag = "1")]
    pub command: Option<Digest>,
    #[prost(message, optional, tag = "2")]
    pub root: Option<Digest>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Get {
    #[prost(string, tag = "1")]
    pub instance: String,
    #[prost(message, optional, tag = "2")]
    pub action: Option<Digest>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Update {
    #[prost(string, tag = "1")]
    pub instance: String,
    #[prost(message, optional, tag = "2")]
    pub action: Option<Digest>,
    #[prost(message, optional, tag = "3")]
    pub result: Option<ActionResult>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ActionResult {
    #[prost(message, repeated, tag = "2")]
    pub files: Vec<OutputFile>,
    #[prost(int32, tag = "4")]
    pub exit: i32,
}
#[derive(Clone, PartialEq, Message)]
pub struct OutputFile {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(message, optional, tag = "2")]
    pub digest: Option<Digest>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Many {
    #[prost(string, tag = "1")]
    pub instance: String,
    #[prost(message, repeated, tag = "2")]
    pub digests: Vec<Digest>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Missing {
    #[prost(message, repeated, tag = "2")]
    pub digests: Vec<Digest>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Status {
    #[prost(int32, tag = "1")]
    pub code: i32,
}
#[derive(Clone, PartialEq, Message)]
pub struct BatchReadResponse {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<ReadItem>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ReadItem {
    #[prost(message, optional, tag = "1")]
    pub digest: Option<Digest>,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    pub status: Option<Status>,
    #[prost(int32, tag = "4")]
    pub compressor: i32,
}
#[derive(Clone, PartialEq, Message)]
pub struct BatchUpdate {
    #[prost(string, tag = "1")]
    pub instance: String,
    #[prost(message, repeated, tag = "2")]
    pub items: Vec<WriteItem>,
}
#[derive(Clone, PartialEq, Message)]
pub struct WriteItem {
    #[prost(message, optional, tag = "1")]
    pub digest: Option<Digest>,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
pub struct BatchUpdateResponse {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<WriteStatus>,
}
#[derive(Clone, PartialEq, Message)]
pub struct WriteStatus {
    #[prost(message, optional, tag = "1")]
    pub digest: Option<Digest>,
    #[prost(message, optional, tag = "2")]
    pub status: Option<Status>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Read {
    #[prost(string, tag = "1")]
    pub resource: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct Chunk {
    #[prost(bytes = "vec", tag = "10")]
    pub data: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Write {
    #[prost(string, tag = "1")]
    pub resource: String,
    #[prost(int64, tag = "2")]
    pub offset: i64,
    #[prost(bool, tag = "3")]
    pub finish: bool,
    #[prost(bytes = "vec", tag = "10")]
    pub data: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Written {
    #[prost(int64, tag = "1")]
    pub committed: i64,
}
#[derive(Clone, PartialEq, Message)]
pub struct Capabilities {
    #[prost(message, optional, tag = "1")]
    pub cache: Option<CacheCapabilities>,
    #[prost(message, optional, tag = "2")]
    pub execution: Option<ExecutionCapabilities>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ExecutionCapabilities {
    #[prost(bool, tag = "2")]
    pub enabled: bool,
}
#[derive(Clone, PartialEq, Message)]
pub struct CacheCapabilities {
    #[prost(int32, repeated, tag = "6")]
    pub compressors: Vec<i32>,
}
