//! Dispatches writing and embedding calls to direct OpenAI / Anthropic adapters when their keys
//! are configured on `AiClient`, falling back seamlessly to OpenRouter for any model without a
//! configured direct provider.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::answer::OurSide;
use crate::anthropic::Anthropic;
use crate::http::Http;
use crate::models::{Maker, Model, Vendor};
use crate::openai::OpenAi;
use crate::openrouter::OpenRouter;
use crate::vendor::{
    EmbedCall, EmbedReply, Embedder, RequestFailed, WriteCall, WriteReply, Writer,
};

#[derive(Clone)]
pub(crate) struct Router {
    http: Http,
    openrouter: Arc<OpenRouter>,
    openai: Option<Arc<OpenAi>>,
    anthropic: Option<Arc<Anthropic>>,
}

impl Router {
    pub(crate) fn new(openrouter_key: Option<&str>, http: Http) -> Router {
        Router {
            openrouter: Arc::new(OpenRouter::new(openrouter_key, http.clone())),
            openai: None,
            anthropic: None,
            http,
        }
    }

    pub(crate) fn with_direct_openai(&self, key: &str) -> Router {
        Router {
            http: self.http.clone(),
            openrouter: Arc::clone(&self.openrouter),
            openai: Some(Arc::new(OpenAi::new(key, self.http.clone()))),
            anthropic: self.anthropic.clone(),
        }
    }

    pub(crate) fn with_direct_anthropic(&self, key: &str) -> Router {
        Router {
            http: self.http.clone(),
            openrouter: Arc::clone(&self.openrouter),
            openai: self.openai.clone(),
            anthropic: Some(Arc::new(Anthropic::new(key, self.http.clone()))),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_adapters(
        openrouter: OpenRouter,
        openai: Option<OpenAi>,
        anthropic: Option<Anthropic>,
        http: Http,
    ) -> Router {
        Router {
            http,
            openrouter: Arc::new(openrouter),
            openai: openai.map(Arc::new),
            anthropic: anthropic.map(Arc::new),
        }
    }

    fn writer_for(&self, model: &Model) -> &dyn Writer {
        if model.direct_slug().is_some() {
            match model.maker() {
                Maker::OpenAi => {
                    if let Some(openai) = &self.openai {
                        return openai.as_ref();
                    }
                }
                Maker::Anthropic => {
                    if let Some(anthropic) = &self.anthropic {
                        return anthropic.as_ref();
                    }
                }
                _ => {}
            }
        }
        self.openrouter.as_ref()
    }

    fn embedder_for(&self, model: &Model) -> &dyn Embedder {
        if model.direct_slug().is_some() && model.maker() == Maker::OpenAi {
            if let Some(openai) = &self.openai {
                return openai.as_ref();
            }
        }
        self.openrouter.as_ref()
    }
}

#[async_trait]
impl Writer for Router {
    fn vendor_for(&self, model: &Model) -> Vendor {
        self.writer_for(model).vendor_for(model)
    }

    fn ready_for(&self, model: &Model) -> Result<(), OurSide> {
        self.writer_for(model).ready_for(model)
    }

    fn encode(&self, call: &WriteCall) -> Result<Vec<u8>, OurSide> {
        self.writer_for(&call.model).encode(call)
    }

    async fn send(&self, model: Model, body: Vec<u8>, input: Option<Arc<Value>>) -> Result<WriteReply, RequestFailed> {
        self.writer_for(&model).send(model, body, input).await
    }
}

#[async_trait]
impl Embedder for Router {
    fn vendor_for(&self, model: &Model) -> Vendor {
        self.embedder_for(model).vendor_for(model)
    }

    fn ready_for(&self, model: &Model) -> Result<(), OurSide> {
        self.embedder_for(model).ready_for(model)
    }

    fn encode(&self, call: &EmbedCall) -> Result<Vec<u8>, OurSide> {
        self.embedder_for(&call.model).encode(call)
    }

    async fn send(&self, model: Model, body: Vec<u8>) -> Result<EmbedReply, RequestFailed> {
        self.embedder_for(&model).send(model, body).await
    }
}
