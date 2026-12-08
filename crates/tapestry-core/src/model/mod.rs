//! Model clients and provider integrations.

pub mod chat_model;
mod llm_trait;
pub mod response_model;
mod stream;

pub use chat_model::{MockLlm, OpenAiChatModel};
pub use llm_trait::Llm;
pub use response_model::OpenAiResponseModel;
pub use stream::{ModelStream, ModelStreamSource};

pub mod genai;
