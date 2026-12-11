"""Native MCP projection of typed operations protected by a caller's scope.

The embedding service supplies the authorization and dispatch implementation.
This module deliberately does not infer a scope from the current connection:
a delayed call must never acquire a different live scope.
"""
from __future__ import annotations

import inspect
from typing import Any, Callable


def register_scoped_tool(mcp, contract: Callable, dispatch: Callable) -> None:
    """Expose a single typed operation, without a generic tool-name/args relay.

    The contract function describes the operation only; it is never executed.
    Dispatch must authenticate the scope and reconcile the operation identifier.
    """
    signature = inspect.signature(contract, eval_str=True)
    fields = tuple(signature.parameters.values())
    if any(p.name in {"scope_token", "operation_id"} for p in fields):
        raise ValueError("Reserved scoped tool parameter")
    prefix = (
        inspect.Parameter("scope_token", inspect.Parameter.KEYWORD_ONLY, annotation=str),
        inspect.Parameter("operation_id", inspect.Parameter.KEYWORD_ONLY, annotation=str),
    )
    if any(p.kind not in {inspect.Parameter.POSITIONAL_OR_KEYWORD, inspect.Parameter.KEYWORD_ONLY}
           for p in fields):
        raise ValueError("Only named tool parameters are supported")
    params = tuple(p.replace(kind=inspect.Parameter.KEYWORD_ONLY) for p in fields)

    async def invoke(*, scope_token: str, operation_id: str, **kwargs: Any) -> dict:
        return await dispatch(scope_token, contract.__name__, kwargs, operation_id)

    invoke.__name__ = contract.__name__
    invoke.__signature__ = inspect.Signature(prefix + params, return_annotation=dict)
    invoke.__annotations__ = {p.name: p.annotation for p in prefix + params}
    invoke.__annotations__["return"] = dict
    mcp.add_tool(
        invoke, name=contract.__name__,
        description=(inspect.getdoc(contract) or contract.__name__) +
        " Supply the assigned scope_token and a unique operation_id; repeat the same operation_id only to reconcile an uncertain result.",
    )
