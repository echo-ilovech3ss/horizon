import io
import json
from pathlib import Path
import tempfile
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

# The standalone imports change sys.path and cache tools' test_* modules by bare names.
# Neither may stay to shadow unittest discovery's tests/ modules.
with patch.object(sys, 'path', sys.path.copy()), patch.dict(sys.modules):
    from tools import far_bench as bench


class FarBenchWindowTests(unittest.TestCase):
    def test_server_cpu_includes_work_before_the_last_bot_joins(self):
        clock = [1000.0]
        cpu = [20.0, 100.0]  # Cumulative far-thread and whole-server CPU before launch.

        def joined(*args):
            clock[0] += 2.0
            cpu[0] += 2.0
            cpu[1] += 3.0

        server = SimpleNamespace(process=SimpleNamespace(pid=123), wait_for=joined, stop=lambda: None)

        def launch(command, **kwargs):
            # Early requests finish while later bots join, before setup's delay ends.
            cpu[0] += 2.0
            cpu[1] += 5.0
            tile = {'planned': 1, 'served': 1, 'refused': 0, 'lost': 0, 'bytes': 10,
                    'seconds': 1.0, 'latency_ms_p50': 0, 'dump_failed': False}
            report = Path(command[command.index('--report') + 1])
            report.write_text(json.dumps({'per_bot': [{'far': tile} for _ in range(8)]}))
            return SimpleNamespace(stdout=io.StringIO('{"far_done":8}\n'), poll=lambda: 0, wait=lambda: 0)

        def delay(seconds):
            clock[0] += seconds
            cpu[1] += 1.0

        def thread(target, **kwargs):
            return SimpleNamespace(start=target)

        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            out = directory / 'out'
            out.mkdir()
            with patch.object(bench, 'server', return_value=(server, 25565)), \
                    patch.object(bench, 'thread_cpu', side_effect=lambda *args: tuple(cpu)), \
                    patch.object(bench.subprocess, 'Popen', side_effect=launch), \
                    patch.object(bench.threading, 'Thread', side_effect=thread), \
                    patch.object(bench.time, 'time', side_effect=lambda: clock[0]), \
                    patch.object(bench.time, 'sleep', side_effect=delay):
                result = bench.run(directory, 'test', 8, 'together', 32, None, directory,
                                   out, False, 'horizon-bots', 90)
        self.assertEqual(result['server_cpu_seconds'], 9.0)
        self.assertEqual(result['far_cpu_seconds'], 4.0)
        self.assertEqual(result['measured_seconds'], 9.0)
        self.assertTrue(result['complete'])


class FarTimingTests(unittest.TestCase):
    def test_summary_lines_are_averaged_by_the_tiles_they_count(self):
        # The server's `[far]` lines (lod_net/timing.rs): a busy ten seconds, then one with nothing sampled.
        lines = (
            '[INFO] [far] 10s: sent 300 (0 cached, 30.0/s) | queue ms avg 10.0 max 40.0 | sample ms avg 4.0 max 9.0 '
            '| worker busy 50% | tick wait ms avg 20.0 max 50.0 | queued to sent ms avg 34.0 max 80.0 '
            '| refused: 2 slots full, 0 other; 0 ignored; 1 held for backlog | 5 workers, 4 allowed\n'
            '[far] 10s: sent 100 (100 cached, 10.0/s) | queue ms avg 30.0 max 60.0 | sample ms - '
            '| worker busy 10% | tick wait ms avg 40.0 max 55.0 | queued to sent ms avg 70.0 max 90.0 '
            '| refused: 0 slots full, 3 other; 0 ignored; 0 held for backlog | 3 workers, 2 allowed | 7 dropped unsampled\n'
            'unrelated line\n')
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / 'server.log'
            log.write_text(lines)
            got = bench.timing(log)
            self.assertIsNone(bench.timing(Path(directory) / 'missing.log'))
        self.assertEqual(got['sent'], 400)
        self.assertEqual(got['cached'], 100)
        self.assertEqual(got['queue_ms'], {'avg': 15.0, 'max': 60.0})
        # Only the 300 tiles that were sampled count for the sampling time.
        self.assertEqual(got['sample_ms'], {'avg': 4.0, 'max': 9.0})
        self.assertEqual(got['tick_wait_ms'], {'avg': 25.0, 'max': 55.0})
        self.assertEqual(got['worker_busy_percent'], 30)
        # Both lines carry a worker suffix, and every value differs: ignoring
        # the allowed count (falling back to the workers) would give 3, not 2.
        self.assertEqual((got['workers'], got['allowed_min']), (5, 2))
        self.assertEqual(got['dropped_unsampled'], 7)
        self.assertEqual((got['refused_slots_full'], got['refused_other'], got['held_for_backlog']), (2, 3, 1))

    def test_legacy_summary_lines_without_a_worker_suffix_default_to_one(self):
        # Before the suffix existed, a line said neither workers nor allowed.
        lines = (
            '[far] 10s: sent 10 (0 cached, 1.0/s) | queue ms avg 1.0 max 2.0 | sample ms avg 1.0 max 2.0 '
            '| worker busy 10% | tick wait ms avg 1.0 max 2.0 | queued to sent ms avg 1.0 max 2.0 '
            '| refused: 0 slots full, 0 other; 0 ignored; 0 held for backlog\n')
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / 'server.log'
            log.write_text(lines)
            got = bench.timing(log)
        self.assertEqual((got['workers'], got['allowed_min']), (1, 1))


class FarFollowTests(unittest.TestCase):
    def test_follow_honours_bot_args_and_link_and_measures_to_the_bots_end(self):
        clock = [1000.0]
        launched = {}
        linked = []

        def wait_for(*args):
            clock[0] += 2.0

        def stop():
            # A slow shutdown: it must not stretch the measured window.
            clock[0] += 100.0

        server = SimpleNamespace(process=SimpleNamespace(pid=123), wait_for=wait_for,
                                 console=lambda *args: None, stop=stop)

        def launch(command, **kwargs):
            launched['command'] = command
            tile = {'planned': 1, 'served': 1, 'refused': 0, 'lost': 0, 'bytes': 10,
                    'seconds': 1.0, 'latency_ms_p50': 0, 'dump_failed': False,
                    'follow': {'ring_ms': [None, 12.0], 'first_ms': [None, 3.0], 'wasted': 1,
                               'near_wait_ms_p50': 1.0, 'near_wait_ms_p95': 2.0,
                               'near_wait_ms_max': 3.0}}
            report = Path(command[command.index('--report') + 1])
            report.write_text(json.dumps({'per_bot': [{'far': tile}]}))
            return SimpleNamespace(stdout=io.StringIO(''), poll=lambda: 0, wait=lambda: 0)

        def serve(listen, port, rate, delay):
            linked.append((listen, port, rate, delay))
            return SimpleNamespace(close=lambda: launched.__setitem__('link_closed', True))

        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            out = directory / 'out'
            out.mkdir()
            with patch.object(bench, 'server', return_value=(server, 25565)), \
                    patch.object(bench, 'thread_cpu', side_effect=lambda *args: (0.0, 0.0)), \
                    patch.object(bench.subprocess, 'Popen', side_effect=launch), \
                    patch.object(bench.far_link, 'serve', side_effect=serve), \
                    patch.object(bench.lab, 'free_port', return_value=40000), \
                    patch.object(bench.time, 'time', side_effect=lambda: clock[0]), \
                    patch.object(bench.time, 'sleep', side_effect=lambda s: clock.__setitem__(0, clock[0] + s)):
                result = bench.follow(directory, 'test', 'tp', 1, 32, None, directory, out,
                                      'horizon-bots', 90, 10, 100, '1.0',
                                      ['--far-inflight', '1'], (1250000.0, 50.0))
        command = launched['command']
        # The bots go through the link to the server, with the bot arguments asked for.
        self.assertEqual(linked, [(40000, 25565, 1250000.0, 0.05)])
        self.assertTrue(launched['link_closed'])
        self.assertEqual(command[command.index('--server') + 1], '127.0.0.1:40000')
        self.assertEqual(command[command.index('--far-inflight') + 1], '1')
        self.assertEqual(result['link'], (1250000.0, 50.0))
        # Measured to the bots' end (the 2 simulated seconds), not through the shutdown.
        self.assertEqual(result['measured_seconds'], 2.0)


if __name__ == '__main__':
    unittest.main()
