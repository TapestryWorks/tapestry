//! Chat Completions `Llm` implementations.

mod mock_llm;
mod openai_chat_model;

pub use mock_llm::MockLlm;
pub use openai_chat_model::OpenAiChatModel;
