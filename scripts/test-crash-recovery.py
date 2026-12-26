#!/usr/bin/env python3
"""Cells for crash-resume.py and crash-rca.py, from the crashes of 2026-12-25 and 12-26."""
import datetime, importlib.util, os, unittest, urllib.error

HERE = os.path.dirname(os.path.abspath(__file__))


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), os.path.join(HERE, name + ".py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


resume, rca = load("crash-resume"), load("crash-rca")
BOOT = 1798274753


def rec(kind, before, content="x", stop=None, model="claude-opus-5-6", **extra):
    at = datetime.datetime.fromtimestamp(BOOT - before, datetime.timezone.utc).isoformat()
    msg = {"content": content}
    if kind == "assistant":
        msg.update(stop_reason=stop, model=model)
    return dict({"type": kind, "timestamp": at, "message": msg}, **extra)


def verdict(*records):
    return resume.classify(records, BOOT, 12 * 3600)[0]


STARTED = [{"type": "tool_result", "content": "Command running in background with ID: b1abc. Output is"}]
STOPPED = "<task-notification> <task-id>b1abc</task-id> <status>stopped</status>"


class Resume(unittest.TestCase):
    def test_cut_off_tool_call(self):
        self.assertEqual(verdict(rec("user", 90), rec("assistant", 60, stop="tool_use")), "mid_turn")

    def test_finished_turn_is_left_alone(self):
        self.assertEqual(verdict(rec("user", 90), rec("assistant", 60, stop="end_turn")), "finished")

    def test_dead_background_job(self):
        self.assertEqual(verdict(rec("user", 90, STARTED), rec("assistant", 60, stop="end_turn")), "lost_job")

    def test_job_that_reported_back(self):
        done = "<task-notification> <task-id>b1abc</task-id> <status>completed</status>"
        self.assertEqual(verdict(rec("user", 90, STARTED), rec("user", 80, done), rec("assistant", 60, stop="end_turn")), "finished")

    def test_unanswered_notice_from_an_earlier_restart(self):
        self.assertEqual(verdict(rec("assistant", 9000, stop="end_turn"), rec("user", 8000, STOPPED)), "lost_job")

    def test_a_worker_that_moved_since_boot_gets_nothing(self):
        self.assertEqual(verdict(rec("assistant", 60, stop="tool_use"), rec("assistant", -30, stop="end_turn")), "already_moving")

    def test_restart_filler_is_not_an_answer(self):
        self.assertEqual(verdict(rec("assistant", 60, stop="tool_use"), rec("assistant", -5, stop="stop_sequence", model="<synthetic>")), "mid_turn")

    def test_idle_compaction_is_not_a_turn(self):
        self.assertEqual(verdict(rec("assistant", 900, stop="end_turn"),
                                 rec("user", 60, "This session is being continued from a previous conversation")), "finished")

    def test_owner_interrupt_stays_stopped(self):
        self.assertEqual(verdict(rec("assistant", 90, stop="tool_use"), rec("user", 60, "[Request interrupted by user]")), "finished")

    def test_old_work_is_not_revived(self):
        self.assertEqual(verdict(rec("assistant", 90000, stop="tool_use")), "finished")

    def test_a_loaded_machine_holds_the_send_and_a_bound_ends_it(self):
        busy, calm = (1e6, 0, 0), (0, 0, 0)
        readings = iter([busy, busy, calm])
        self.assertEqual(resume.wait_for_calm(1.5, 600, lambda: next(readings), lambda _: None), 570)
        self.assertEqual(resume.wait_for_calm(1.5, 30, lambda: busy, lambda _: None), 0)


    def test_a_server_still_coming_up_is_waited_for(self):
        def answers(*codes):
            left = list(codes)
            def fetch(base, path):
                code = left.pop(0)
                if code != 200:
                    raise urllib.error.HTTPError(base + path, code, "x", None, None)
                return ["w"]
            return fetch
        nap = lambda _: None
        self.assertEqual(resume.list_workers("", 3, answers(503, 503, 200), nap), ["w"])
        for codes in ((503, 503, 503), (403, 200)):  # a bound, and a refusal is final
            with self.assertRaises(urllib.error.HTTPError):
                resume.list_workers("", 3, answers(*codes), nap)


class Rca(unittest.TestCase):
    boot = datetime.datetime(2026, 12, 21, 9, 41, 46).timestamp()
    wtmp = "reboot time      Mon Dec 21 09:41\nshutdown time    Mon Dec 21 09:40\n"

    def test_recorded_shutdown_is_clean(self):
        self.assertIs(rca.shutdown_record(self.boot, self.boot - 132, self.wtmp)[0], True)

    def test_fast_crash_is_not_clean(self):
        self.assertIs(rca.shutdown_record(self.boot, self.boot - 41, "reboot time      Mon Dec 21 09:41\n")[0], False)

    def test_an_older_shutdown_does_not_excuse_a_crash(self):
        later = datetime.datetime(2026, 12, 25, 16, 38, 30).timestamp()
        self.assertIs(rca.shutdown_record(later, later - 1142, self.wtmp)[0], False)

    def test_unreadable_record_is_not_called_a_crash(self):
        for text in ("", "reboot time  sam. 26 dec. 03:45 CET\n",
                     "reboot time      Mon Dec 21 09:41\nshutdown time    lun. 21 dec. 09:40\n"):
            clean, found = rca.shutdown_record(self.boot, self.boot - 41, text)
            self.assertIsNone(clean)
            self.assertIn("could not be read", found)

    def test_causes(self):
        stall = rca.judge("panic(cpu 0): userspace watchdog timeout: WindowServer", "", 13490, 12000, 90)[0]
        self.assertIn("free disk fell to 13 GB", stall)
        self.assertIn("power-button reset", rca.judge("", "rst btn_rst,btn_seq_reset", 174953, 24762, 31)[0])
        self.assertIn("power loss", rca.judge("", "", 174953, 24762, 31)[0])


if __name__ == "__main__":
    unittest.main()
