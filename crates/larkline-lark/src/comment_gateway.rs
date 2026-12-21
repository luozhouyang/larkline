//! Lark drive comment adapter implementing the comment `CommentGateway` port.

use async_trait::async_trait;
use larkline_comments::domain::{Comment, CommentRef};
use larkline_comments::ports::{CommentGateway, CommentGatewayError};

use crate::comments;
use crate::rest::{RestClient, RestError};

fn map_error(error: RestError) -> CommentGatewayError {
    match error {
        RestError::Api { code, message } => CommentGatewayError::api(code, message),
        other => CommentGatewayError::message(other.to_string()),
    }
}

#[derive(Clone)]
pub struct LarkCommentGateway {
    rest: RestClient,
}

impl LarkCommentGateway {
    pub fn new(rest: RestClient) -> Self {
        Self { rest }
    }
}

#[async_trait]
impl CommentGateway for LarkCommentGateway {
    async fn fetch_thread(
        &self,
        target: &CommentRef,
    ) -> Result<Option<Comment>, CommentGatewayError> {
        comments::fetch(&self.rest, target).await.map_err(map_error)
    }

    async fn reply(&self, target: &CommentRef, text: &str) -> Result<(), CommentGatewayError> {
        comments::reply(&self.rest, target, text)
            .await
            .map_err(map_error)
    }

    async fn reply_top_level(
        &self,
        file_token: &str,
        file_type: &str,
        text: &str,
    ) -> Result<(), CommentGatewayError> {
        comments::reply_top_level(&self.rest, file_token, file_type, text)
            .await
            .map_err(map_error)
    }

    async fn add_reaction(
        &self,
        file_token: &str,
        file_type: &str,
        reply_id: &str,
        emoji_type: &str,
    ) -> Result<(), CommentGatewayError> {
        comments::add_reaction(&self.rest, file_token, file_type, reply_id, emoji_type)
            .await
            .map_err(map_error)
    }

    async fn remove_reaction(
        &self,
        file_token: &str,
        file_type: &str,
        reply_id: &str,
        emoji_type: &str,
    ) -> Result<(), CommentGatewayError> {
        comments::remove_reaction(&self.rest, file_token, file_type, reply_id, emoji_type)
            .await
            .map_err(map_error)
    }
}
