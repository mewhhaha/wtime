"""Reservation boundaries of the standalone x64 prefix."""
from pathlib import Path
import tempfile
import unittest

import x64_context as ctx


class Context(unittest.TestCase):
    def test_stock(self):
        slots = {name: (start, start + size) for name, start, size in ctx.layout()}
        self.assertEqual(slots["ENV_KEYS"], (392, 904))
        self.assertEqual(slots["FILE_BUFFER"], (1000, 1008))
        self.assertEqual(slots["HW_CAPS_SLOT"], (48, 56))
        self.assertEqual(sum(end-start for start, end in slots.values()), 1008)
        ctx.check(Path(__file__).resolve().parents[1] / "src/aot")

    def test_adjacent_private_ranges(self):
        rows = [("WORKERS", 840, 32), ("VDSO", 872, 8), ("SCRATCH", 880, 8),
                ("PAD", 888, 16), ("FEATURES", 1008, 8), ("REGISTRY", 1016, 8)]
        self.assertEqual(sum(size for _, _, size in ctx.layout(56, rows)), 1024)
        self.assertIn("CTX_ENV_LIMIT: i32 = 56;", ctx.render(56, rows))
        for n in (57, 64):
            with self.subTest(limit=n), self.assertRaisesRegex(ValueError, "ENV_KEYS"):
                ctx.layout(n, rows)

    def test_overlap(self):
        for start, width in [(880, 8), (884, 4), (884, 8), (876, 8), (872, 16),
                             (839, 2), (896, 16), (1000, 8), (1004, 8), (1012, 8)]:
            with self.subTest(start=start, width=width), self.assertRaisesRegex(ValueError, "overlaps"):
                ctx.layout(56, [("SCRATCH", 880, 8), ("FEATURES", 1008, 8),
                                ("NEW", start, width)])

    def test_malformed(self):
        for limit in (-1, 0, 1, 65, 56.0):
            with self.subTest(limit=limit), self.assertRaises(ValueError):
                ctx.layout(limit)
        for name, start, size in [("X", -8, 8), ("X", 1024, 8), ("X", 1016, 16),
                                  ("X", 841, 8), ("X", 840, 4), ("X", 840, 0),
                                  ("FILE_BUFFER", 840, 8), ("CTX_BYTES", 840, 8),
                                  ("X", "880 + 0", 8), ("bad-name", 840, 8)]:
            with self.subTest(field=name, start=start, size=size), self.assertRaises(ValueError):
                ctx.layout(56, [(name, start, size)])

    def test_stale_generation(self):
        with tempfile.TemporaryDirectory() as work:
            aot = Path(work)
            src = Path(__file__).resolve().parents[1] / "src/aot"
            host = aot / "x64_host.goose"
            host.write_bytes((src / host.name).read_bytes())
            asm = aot / "x64_asm.goose"
            for change in ("884", "880 + 0", "1000 + 0"):
                asm.write_text(ctx.render().replace("= 1000;", f"= {change};"))
                with self.assertRaisesRegex(ValueError, "stale"):
                    ctx.check(aot)
            ctx.check(aot, write=True)
            ctx.check(aot)
            host.write_text(host.read_text().replace("CTX_ENV_LIMIT", "64"))
            with self.assertRaisesRegex(ValueError, "grant bound"):
                ctx.check(aot)


if __name__ == "__main__":
    unittest.main()
