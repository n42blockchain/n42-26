//! Calls into reth's RPC methods from inside the process.
//!
//! Reth's own copy of jsonrpsee (since v2.12.0) has neither `Methods::call`
//! nor `Methods::subscribe`; both are here, over `raw_json_request`.

use jsonrpsee::{
    core::server::Methods,
    types::{ErrorCode, ErrorObjectOwned, Id, Request, Response, ResponsePayload},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, value::to_raw_value};
use tokio::sync::mpsc;

/// The items of a subscription; dropping it ends the subscription.
#[derive(Debug)]
pub struct Items(mpsc::Receiver<String>);

impl Items {
    /// The next item, or `None` when the subscription has ended.
    pub async fn next(&mut self) -> Option<Value> {
        let mut message: Value = serde_json::from_str(&self.0.recv().await?).ok()?;
        Some(message["params"]["result"].take())
    }
}

/// Calls `method` with `params`, a list.
pub async fn call<T: DeserializeOwned>(
    methods: &Methods,
    method: &str,
    params: impl Serialize,
) -> Result<T, ErrorObjectOwned> {
    let (result, _) = request(methods, method, params, 1).await?;
    serde_json::from_value(result).map_err(internal)
}

/// Subscribes with `method`; at most `buffer` items wait to be read.
pub async fn subscribe(
    methods: &Methods,
    method: &str,
    params: impl Serialize,
    buffer: usize,
) -> Result<Items, ErrorObjectOwned> {
    let (_, items) = request(methods, method, params, buffer).await?;
    Ok(Items(items))
}

async fn request(
    methods: &Methods,
    method: &str,
    params: impl Serialize,
    buffer: usize,
) -> Result<(Value, mpsc::Receiver<String>), ErrorObjectOwned> {
    let params = to_raw_value(&params).map_err(internal)?;
    let request = serde_json::to_string(&Request::borrowed(method, Some(&params), Id::Number(0)))
        .map_err(internal)?;
    let (response, items) = methods
        .raw_json_request(&request, buffer)
        .await
        .map_err(internal)?;
    let response: Response<'_, Value> = serde_json::from_str(&response).map_err(internal)?;
    match response.payload {
        ResponsePayload::Success(result) => Ok((result.into_owned(), items)),
        ResponsePayload::Error(error) => Err(error.into_owned()),
    }
}

fn internal(error: serde_json::Error) -> ErrorObjectOwned {
    let code = ErrorCode::InternalError.code();
    ErrorObjectOwned::owned(code, error.to_string(), None::<()>)
}
