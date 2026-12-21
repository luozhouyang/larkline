//! Inbound attachment resolution port.

use async_trait::async_trait;

use larkline_kernel::config::ProfileConfig;
use larkline_kernel::domain::message::{PromptAttachment, ResourceDescriptor};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaAttachmentKind {
    Image,
    File,
    Audio,
    Video,
    Sticker,
}

impl MediaAttachmentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::File => "file",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Sticker => "sticker",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDecision {
    Accepted,
    Rejected,
    Skipped,
}

impl MediaDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRequiredness {
    Required,
    Optional,
}

impl MediaRequiredness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Optional => "optional",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedAttachment {
    pub path: std::path::PathBuf,
    pub kind: MediaAttachmentKind,
    pub size: u64,
    pub mime: String,
    pub hash: String,
    pub source_message_id: String,
    pub source_file_key: String,
    pub original_name: Option<String>,
    pub requiredness: MediaRequiredness,
    pub decision: MediaDecision,
    pub rejection_reason: Option<String>,
}

impl NormalizedAttachment {
    pub fn is_accepted(&self) -> bool {
        self.decision == MediaDecision::Accepted
    }

    pub fn is_image(&self) -> bool {
        self.kind == MediaAttachmentKind::Image
    }

    pub fn to_prompt_attachment(&self) -> PromptAttachment {
        PromptAttachment {
            path: self.path.to_string_lossy().into_owned(),
            kind: self.kind.as_str().to_string(),
            hash: Some(self.hash.clone()),
            size: Some(self.size),
            mime: Some(self.mime.clone()),
            source_message_id: Some(self.source_message_id.clone()),
            requiredness: Some(self.requiredness.as_str().to_string()),
            decision: Some(self.decision.as_str().to_string()),
            rejection_reason: self.rejection_reason.clone(),
        }
    }
}

pub fn to_prompt_attachments(attachments: &[NormalizedAttachment]) -> Vec<PromptAttachment> {
    attachments
        .iter()
        .map(NormalizedAttachment::to_prompt_attachment)
        .collect()
}

#[async_trait]
pub trait MediaResolverPort: Send + Sync {
    async fn resolve(
        &self,
        resources: &[ResourceDescriptor],
        profile: &ProfileConfig,
    ) -> Vec<NormalizedAttachment>;
}
