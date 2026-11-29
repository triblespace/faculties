//! WeMM query schema: text and content queries a process asks the
//! resident maintainer to embed, and its answers (`crate::wemm::resident`). Both live in one
//! signer-private, pile-local collection named `wemm-queries`, which is not
//! a faculty collection (`collection_names::table`) and is never selected
//! for sync.
//!
//! A query is one intrinsic entity: its [`query_text`], or the
//! [`query_content`] of a stored content, and the model it asks for, named by the semantic WeMM index identity attributes
//! (`triblespace_search::semantic_wemm::{model_collection, model_root,
//! wemm_kernel_profile}`). An answer is one intrinsic entity naming the
//! query it [`answers`] and either the query's [`embedding`] or the
//! [`refusal`] the model gives its text or content.
//!
//! Every attribute below was minted with `trible genid`.

use triblespace::prelude::*;
use triblespace_search::schemas::Embedding;

attributes! {
    /// The text a query asks to have embedded.
    "90033530FFC4FCC39B331DD63F4A0D54" as query_text: inlineencodings::Handle<blobencodings::UTF8String>;
    /// The stored content a query asks to have embedded, read the way the
    /// WeMM index reads it (`triblespace_search::semantic_wemm::content_input`):
    /// an image whole, the text of text, HTML or a PDF. The bytes are the
    /// pile's own blob; the query adds none.
    "2C59017EE2BD1576E68AC50C37D5A1C8" as query_content: inlineencodings::Handle<blobencodings::RawBytes>;
    /// The query an answer answers.
    "8A3B2C373C6E788E1DDE3F42D05BB08A" as answers: inlineencodings::GenId;
    /// The query's embedding, as the model the query names computed it.
    "B55B5B26F504820BF546A3C2F827734B" as embedding: inlineencodings::Handle<Embedding>;
    /// Why the model the query names gives its text or content no
    /// embedding, a property of the input (a text over the token limit, a
    /// content with nothing it reads), so the question is never asked again.
    "7BDABE2EEE5B8A9E3F92E3E225F4E922" as refusal: inlineencodings::Handle<blobencodings::UTF8String>;
}
