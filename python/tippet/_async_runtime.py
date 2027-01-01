"""Dedicated background asyncio event loop thread for driving async Python Sources."""

from __future__ import annotations

import asyncio
import atexit
import threading
from typing import Any

_lock = threading.Lock()
_loop: asyncio.AbstractEventLoop | None = None
_thread: threading.Thread | None = None


def _run_loop(loop: asyncio.AbstractEventLoop, started: threading.Event) -> None:
    asyncio.set_event_loop(loop)
    loop.call_soon(started.set)
    try:
        loop.run_forever()
    finally:
        loop.close()


def _shutdown_background_loop() -> None:
    global _loop, _thread
    with _lock:
        loop = _loop
        thread = _thread
        _loop = None
        _thread = None

    if loop is not None and not loop.is_closed():
        try:
            loop.call_soon_threadsafe(loop.stop)
        except RuntimeError:
            pass
    if thread is not None and thread.is_alive():
        thread.join(timeout=1.0)


atexit.register(_shutdown_background_loop)


def _get_background_loop() -> asyncio.AbstractEventLoop:
    """Return the lazily-started dedicated background asyncio event loop."""
    global _loop, _thread
    loop = _loop
    if loop is not None and not loop.is_closed() and _thread is not None and _thread.is_alive():
        return loop

    with _lock:
        if (
            _loop is not None
            and not _loop.is_closed()
            and _thread is not None
            and _thread.is_alive()
        ):
            return _loop

        new_loop = asyncio.new_event_loop()
        started = threading.Event()
        thread = threading.Thread(
            target=_run_loop,
            args=(new_loop, started),
            name="tippet-asyncio-loop",
            daemon=True,
        )
        thread.start()
        started.wait()
        _loop = new_loop
        _thread = thread
        return new_loop


class _AsyncSourceDriver:
    """Drives a single async iterator on the background asyncio loop."""

    __slots__ = ("_aiter", "_active_task", "_closed", "_loop")

    def __init__(self, aiter: Any) -> None:
        self._aiter = aiter
        self._active_task: asyncio.Task[None] | None = None
        self._closed = False
        self._loop = _get_background_loop()

    def schedule_next(self, completer: Any) -> None:
        self._loop.call_soon_threadsafe(self._start_next, completer)

    def _start_next(self, completer: Any) -> None:
        if self._closed:
            completer.set_done()
            return
        self._active_task = self._loop.create_task(self._pull_next(completer))

    async def _pull_next(self, completer: Any) -> None:
        try:
            item = await self._aiter.__anext__()
        except StopAsyncIteration:
            self._closed = True
            completer.set_done()
        except asyncio.CancelledError as exc:
            if self._closed:
                raise
            completer.set_error(exc)
        except BaseException as exc:
            completer.set_error(exc)
        else:
            completer.set_item(item)
        finally:
            self._active_task = None

    def schedule_close(self, completer: Any) -> None:
        self._loop.call_soon_threadsafe(self._start_close, completer)

    def _start_close(self, completer: Any) -> None:
        self._loop.create_task(self._run_close(completer))

    async def _run_close(self, completer: Any) -> None:
        try:
            self._closed = True
            task = self._active_task
            if task is not None and not task.done():
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass
                except BaseException:
                    pass
            aclose = getattr(self._aiter, "aclose", None)
            if aclose is not None:
                await aclose()
        except BaseException as exc:
            completer.set_error(exc)
        else:
            completer.set_done()


def create_driver(aiter: Any) -> _AsyncSourceDriver:
    """Create a driver for an async iterator on the background asyncio loop."""
    return _AsyncSourceDriver(aiter)
