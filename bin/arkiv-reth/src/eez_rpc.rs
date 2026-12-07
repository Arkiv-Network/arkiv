use std::sync::Arc;

use alloy_primitives::{B256, Bytes};
use arkiv_bindings::protocol::{EEZ_CLEAR_METHOD, EEZ_STAGE_METHOD};
use arkiv_reth_executor::{EezPatchStage, StageError};
use jsonrpsee::{RpcModule, core::RegisterMethodError, types::ErrorObjectOwned};

pub fn module(stage: Arc<EezPatchStage>) -> Result<RpcModule<EezPatchStage>, RegisterMethodError> {
    let mut module = RpcModule::from_arc(stage);
    module.register_method(EEZ_STAGE_METHOD, |params, stage, _| {
        let payload = params.one::<Bytes>()?;
        stage.stage(payload).map_err(rpc_error)
    })?;
    module.register_method(EEZ_CLEAR_METHOD, |params, stage, _| {
        let id = params.one::<B256>()?;
        stage.clear(id).map_err(rpc_error)
    })?;
    Ok(module)
}

fn rpc_error(error: StageError) -> ErrorObjectOwned {
    let code = match error {
        StageError::Malformed => -32602,
        StageError::Busy => -32000,
        StageError::Unavailable => -32603,
    };
    ErrorObjectOwned::owned(code, error.to_string(), None::<()>)
}
