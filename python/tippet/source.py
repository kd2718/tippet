"""Python custom Source base class, decorator, and extraction options."""

from __future__ import annotations

from collections.abc import Callable, Iterator
from dataclasses import dataclass
import functools
import inspect
from typing import Any, overload


@dataclass(frozen=True, slots=True)
class ExtractOptions:
    """Parameters passed to a custom Source's ``extract`` method."""

    batch_size: int
    cursor: Any | None = None


class Source:
    """Base class for synchronous custom Tippet **Sources**.

    Subclasses implement ``extract(options)`` returning an iterator of Arrow
    PyCapsule-compatible objects (e.g. ``pyarrow.RecordBatch``,
    ``pyarrow.Table``, ``pyarrow.RecordBatchReader``, ``polars.DataFrame``).
    Override ``schema()`` to declare a static Arrow schema upfront, or leave
    it returning ``None`` for dynamic schema discovery on the first batch.
    """

    def schema(self) -> Any | None:
        """Return an Arrow schema object (``__arrow_c_schema__``) or ``None``."""
        return None

    schema._tippet_is_default_schema = True  # type: ignore[attr-defined]

    def extract(self, options: ExtractOptions) -> Iterator[Any]:
        """Yield Arrow PyCapsule-compatible batch/stream objects."""
        raise NotImplementedError("Subclasses of tippet.Source must implement extract().")


def _accepts_options(fn: Callable[..., Any]) -> bool:
    sig = inspect.signature(fn)
    params = list(sig.parameters.values())
    if not params:
        return False
    first = params[0]
    if first.kind in (
        inspect.Parameter.POSITIONAL_ONLY,
        inspect.Parameter.POSITIONAL_OR_KEYWORD,
    ):
        return first.name == "options" or len(params) == 1
    return False


def _resolve_schema(schema: Any | None) -> Any | None:
    if schema is None:
        return None
    if callable(schema) and not hasattr(schema, "__arrow_c_schema__"):
        return schema()
    return schema


def _validate_sync_fn(fn: Callable[..., Any]) -> None:
    if inspect.iscoroutinefunction(fn) or inspect.isasyncgenfunction(fn):
        raise TypeError(
            f"@tippet.source only supports synchronous functions in this version; "
            f"got async function '{getattr(fn, '__name__', fn)}'"
        )


class _BoundFunctionSource(Source):
    def __init__(
        self,
        fn: Callable[..., Iterator[Any]],
        schema: Any | None,
        args: tuple[Any, ...],
        kwargs: dict[str, Any],
        pass_options: bool,
    ) -> None:
        self._fn = fn
        self._schema = schema
        self._args = args
        self._kwargs = kwargs
        self._pass_options = pass_options

    def schema(self) -> Any | None:
        return _resolve_schema(self._schema)

    def extract(self, options: ExtractOptions) -> Iterator[Any]:
        if self._pass_options:
            return self._fn(options, *self._args, **self._kwargs)
        return self._fn(*self._args, **self._kwargs)


class _DecoratedSource(Source):
    def __init__(
        self,
        fn: Callable[..., Iterator[Any]],
        schema: Any | None = None,
    ) -> None:
        _validate_sync_fn(fn)
        self._fn = fn
        self._schema = schema
        self._sig = inspect.signature(fn)
        self._takes_options = _accepts_options(fn)
        functools.update_wrapper(self, fn)

    def schema(self) -> Any | None:
        return _resolve_schema(self._schema)

    def extract(self, options: ExtractOptions) -> Iterator[Any]:
        if self._takes_options:
            return self._fn(options)
        return self._fn()

    def __call__(self, *args: Any, **kwargs: Any) -> Source:
        params = list(self._sig.parameters.values())
        pass_options = False
        if params and params[0].name == "options" and "options" not in kwargs:
            try:
                self._sig.bind(None, *args, **kwargs)
                pass_options = True
            except TypeError:
                pass_options = False
        return _BoundFunctionSource(
            self._fn,
            self._schema,
            args,
            kwargs,
            pass_options,
        )


@overload
def source(fn: Callable[..., Iterator[Any]]) -> _DecoratedSource: ...


@overload
def source(
    fn: None = None,
    *,
    schema: Any | None = None,
) -> Callable[[Callable[..., Iterator[Any]]], _DecoratedSource]: ...


def source(
    fn: Callable[..., Iterator[Any]] | None = None,
    *,
    schema: Any | None = None,
) -> _DecoratedSource | Callable[[Callable[..., Iterator[Any]]], _DecoratedSource]:
    """Decorator turning a synchronous function/generator into a Tippet **Source**.

    Supports both ``@tippet.source`` and ``@tippet.source(schema=...)``.
    """
    if fn is not None:
        return _DecoratedSource(fn, schema=schema)

    def decorator(func: Callable[..., Iterator[Any]]) -> _DecoratedSource:
        return _DecoratedSource(func, schema=schema)

    return decorator
