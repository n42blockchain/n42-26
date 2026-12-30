//! What the node adds to reth's RPC on an Ethereum chain (`N42_ETHEREUM_EL`).

use alloy_primitives::{B256, Bytes};
use jsonrpsee::{
    RpcModule,
    core::RpcResult,
    types::{ErrorObjectOwned, error::INVALID_PARAMS_CODE},
};
use std::future::Future;

/// A `debug_getRawTransaction` that refuses a hash without `0x`, as the
/// execution API asks; reth reads such a hash. `answer` serves the rest.
pub fn raw_transaction_module<F>(
    answer: impl Fn(B256) -> F + Clone + Send + Sync + 'static,
) -> RpcModule<()>
where
    F: Future<Output = RpcResult<Option<Bytes>>> + Send,
{
    let mut module = RpcModule::new(());
    module
        .register_async_method("debug_getRawTransaction", move |params, _| {
            let answer = answer.clone();
            async move {
                let hash: String = params.one()?;
                let refuse = |reason: String| {
                    ErrorObjectOwned::owned(INVALID_PARAMS_CODE, reason, None::<()>)
                };
                if !hash.starts_with("0x") {
                    return Err(refuse("the hash has no 0x prefix".into()));
                }
                answer(hash.parse().map_err(|error| refuse(format!("{error}")))?).await
            }
        })
        .expect("a fresh module has no debug_getRawTransaction");
    module
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inner_rpc::call;

    #[tokio::test]
    async fn a_hash_without_its_prefix_is_refused() {
        let module = raw_transaction_module(async |hash: B256| {
            Ok(Some(Bytes::copy_from_slice(&hash[31..])))
        });
        let ask = async |hash: String| {
            call::<Option<Bytes>>(&module, "debug_getRawTransaction", [hash])
                .await
                .map_err(|error| error.code())
        };
        let digits = format!("{:064x}", 0x2a);
        let answer = Ok(Some(Bytes::from_static(&[0x2a])));
        assert_eq!(ask(format!("0x{digits}")).await, answer);
        for wrong in [digits.clone(), format!("0x{}", &digits[2..])] {
            assert_eq!(ask(wrong).await, Err(INVALID_PARAMS_CODE));
        }
    }
}
