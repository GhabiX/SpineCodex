use crate::tools::context::FunctionToolOutput;

pub(crate) fn success(receipt: String) -> FunctionToolOutput {
    FunctionToolOutput::from_text(receipt, Some(true))
}
