"""専用ワーカーの入力キャンセル。Win32 呼び出しは全て置き換える。"""
import asyncio
from contextlib import ExitStack, nullcontext
import unittest
from unittest.mock import MagicMock, patch

from home_mcp_gateway import desktop, desktop_input as inputs, native_worker


class DesktopWorkerCancelTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.user = MagicMock()
        self.user.GetForegroundWindow.return_value = 0
        self.user.GetKeyboardLayout.return_value = 1
        self.user.GetCursorPos.return_value = False
        self.user.MapVirtualKeyExW.side_effect = lambda vk, mode, layout: vk
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(patch.object(desktop, "_user32", return_value=self.user))
        stack.enter_context(patch.object(desktop, "_physical_pixels", side_effect=nullcontext))
        stack.enter_context(patch.object(inputs, "virtual_bounds", return_value={
            "left": 0, "top": 0, "width": 500, "height": 500,
        }))
        self.sent = []
        stack.enter_context(patch.object(inputs, "send", side_effect=self.record))

    def record(self, user, events, hwnd):
        self.assertIs(user, self.user)
        self.sent.extend(events)
        return len(events)

    async def cancel_on_wait(self, wait_index, **args):
        # 何回目の待機に入ったかをスレッドから通知し、停止要求と競合させる。
        loop = asyncio.get_running_loop()
        reached = asyncio.Event()
        original = inputs._wait
        count = 0

        def wait(seconds):
            nonlocal count
            count += 1
            if count == wait_index:
                loop.call_soon_threadsafe(reached.set)
                original(2)
                raise AssertionError("入力処理の待機が中断されませんでした")
            original(0)

        with patch.object(inputs, "_wait", side_effect=wait):
            task = asyncio.create_task(native_worker.execute({"name": "desktop_act", "args": args}))
            try:
                await asyncio.wait_for(reached.wait(), 3)
            finally:
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 1)
        self.user.SendInput.assert_not_called()
        self.assertIsNone(inputs._cancel.get())

    async def test_drag_releases_button_then_modifiers_before_cancel_returns(self):
        await self.cancel_on_wait(4, action="drag", x=5, y=8, end_x=35, end_y=40,
                                  duration_ms=60_000, modifiers=["Ctrl", "Shift"])
        self.assertEqual([e.mi.dwFlags for e in self.sent if e.type == 0],
                         [inputs.MOVE | inputs.ABSOLUTE | inputs.VIRTUALDESK, *inputs.BUTTONS["left"]])
        self.assertEqual([(e.ki.wVk, e.ki.dwFlags) for e in self.sent if e.type == 1],
                         [(0xA2, 0), (0xA0, 0), (0xA0, inputs.KEYUP), (0xA2, inputs.KEYUP)])
        self.assertEqual([e.type for e in self.sent], [1, 1, 0, 0, 0, 1, 1])

    async def test_cancel_during_modifier_settle_releases_without_click(self):
        await self.cancel_on_wait(1, action="click", x=5, y=5, modifiers=["Alt"])
        self.assertEqual([(e.type, e.ki.dwFlags) for e in self.sent], [(1, 0), (1, inputs.KEYUP)])

    async def test_sequence_stops_and_next_call_is_independent(self):
        await self.cancel_on_wait(1, action="press_key", keys=["Enter", "Tab", "Escape"])
        self.assertEqual([e.ki.wVk for e in self.sent], [0x0D, 0x0D])
        result = await native_worker.execute({
            "name": "desktop_act", "args": {"action": "press_key", "keys": ["Tab"]},
        })
        self.assertTrue(result["value"]["ok"])
        self.assertEqual([e.ki.wVk for e in self.sent], [0x0D, 0x0D, 0x09, 0x09])

    async def test_cancel_during_text_never_dispatches_later_batches(self):
        loop = asyncio.get_running_loop()
        started = asyncio.Event()

        def first_batch(user, events, hwnd):
            count = self.record(user, events, hwnd)
            loop.call_soon_threadsafe(started.set)
            inputs._cancel.get().wait(2)
            return count

        with patch.object(inputs, "send", side_effect=first_batch):
            task = asyncio.create_task(native_worker.execute({
                "name": "desktop_act", "args": {"action": "text", "text": "文" * 300},
            }))
            try:
                await asyncio.wait_for(started.wait(), 3)
            finally:
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 1)
        self.assertEqual(len(self.sent), 512)
        self.assertEqual(self.sent[-1].ki.dwFlags, inputs.UNICODE | inputs.KEYUP)
