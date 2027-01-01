"""Python custom Source base class, decorator, and extraction options."""

from __future__ import annotations

from collections.abc import AsyncIterator, Callable, Iterator
from dataclasses import dataclass
import functools
import inspect
from typing import TYPE_CHECKING, Any, get_type_hints, overload

if TYPE_CHECKING:
    from tippet._tippet import Cursor

SourceStream = Iterator[Any] | AsyncIterator[Any]


@dataclass(frozen=True, slots=True)
class ExtractOptions:
    """Parameters passed to a custom Source's ``extract`` method."""

    batch_size: int
    cursor: Cursor | None = None


class Source:
    """Base class for custom Tippet **Sources** (synchronous or asynchronous).

    Subclasses implement ``extract(options)`` returning an iterator or async
    iterator (e.g. ``def extract(...)`` or ``async def extract(...)``) of Arrow
    PyCapsule-compatible objects (e.g. ``pyarrow.RecordBatch``,
    ``pyarrow.Table``, ``pyarrow.RecordBatchReader``, ``polars.DataFrame``).
    Override ``schema()`` to declare a static Arrow schema upfront, or leave
    it returning ``None`` for dynamic schema discovery on the first batch.
    """

    def schema(self) -> Any | None:
        """Return an Arrow schema object (``__arrow_c_schema__``) or ``None``."""
        return None

    def extract(self, options: ExtractOptions) -> SourceStream:
        """Yield Arrow PyCapsule-compatible batch/stream objects."""
        raise NotImplementedError("Subclasses of tippet.Source must implement extract().")


def _is_extract_options_annotation(
    fn: Callable[..., Any],
    param: inspect.Parameter,
) -> bool:
    if param.annotation is ExtractOptions:
        return True
    if param.annotation is inspect.Parameter.empty:
        return False
    try:
        hints = get_type_hints(fn)
    except (NameError, TypeError, AttributeError, ValueError):
        return False
    return hints.get(param.name) is ExtractOptions


def _accepts_options(fn: Callable[..., Any], sig: inspect.Signature) -> bool:
    params = list(sig.parameters.values())
    if not params:
        return False
    first = params[0]
    if first.kind not in (
        inspect.Parameter.POSITIONAL_ONLY,
        inspect.Parameter.POSITIONAL_OR_KEYWORD,
    ):
        return False
    return first.name == "options" or _is_extract_options_annotation(fn, first)


def _resolve_schema(schema: Any | None) -> Any | None:
    if schema is None:
        return None
    if callable(schema) and not hasattr(schema, "__arrow_c_schema__"):
        return schema()
    return schema


def _validate_source_fn(fn: Callable[..., Any]) -> None:
    if inspect.iscoroutinefunction(fn) and not inspect.isasyncgenfunction(fn):
        raise TypeError(
            f"@tippet.source async functions must be async generators (use 'yield'); "
            f"got coroutine function '{getattr(fn, '__name__', fn)}'"
        )


class _BoundFunctionSource(Source):
    def __init__(
        self,
        fn: Callable[..., SourceStream],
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

    def extract(self, options: ExtractOptions) -> SourceStream:
        if self._pass_options:
            return self._fn(options, *self._args, **self._kwargs)
        return self._fn(*self._args, **self._kwargs)


class _DecoratedSource(Source):
    def __init__(
        self,
        fn: Callable[..., SourceStream],
        schema: Any | None = None,
    ) -> None:
        _validate_source_fn(fn)
        self._fn = fn
        self._schema = schema
        self._sig = inspect.signature(fn)
        self._takes_options = _accepts_options(fn, self._sig)
        self._options_param_name = (
            next(iter(self._sig.parameters)) if self._takes_options else None
        )
        functools.update_wrapper(self, fn)

    def schema(self) -> Any | None:
        return _resolve_schema(self._schema)

    def extract(self, options: ExtractOptions) -> SourceStream:
        if self._takes_options:
            return self._fn(options)
        return self._fn()

    def __call__(self, *args: Any, **kwargs: Any) -> Source:
        pass_options = False
        if (
            self._options_param_name is not None
            and self._options_param_name not in kwargs
        ):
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
def source(fn: Callable[..., SourceStream]) -> _DecoratedSource: ...


@overload
def source(
    fn: None = None,
    *,
    schema: Any | None = None,
) -> Callable[[Callable[..., SourceStream]], _DecoratedSource]: ...


def source(
    fn: Callable[..., SourceStream] | None = None,
    *,
    schema: Any | None = None,
) -> _DecoratedSource | Callable[[Callable[..., SourceStream]], _DecoratedSource]:
    """Decorator turning a sync or async generator function into a Tippet **Source**.

    Supports both ``@tippet.source`` and ``@tippet.source(schema=...)``.
    A first positional parameter named ``options`` or annotated as
    :class:`ExtractOptions` receives the extraction options automatically in
    both bare and called forms.
    """
    if fn is not None:
        return _DecoratedSource(fn, schema=schema)

    def decorator(func: Callable[..., SourceStream]) -> _DecoratedSource:
        return _DecoratedSource(func, schema=schema)

    return decorator
