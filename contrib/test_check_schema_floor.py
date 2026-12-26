"""The operator check gives the kernel's verdict on the floor fixtures.

Run with `python3 contrib/test_check_schema_floor.py`; needs the sqlite3 CLI.
"""

import pathlib
import sqlite3
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "contrib" / "check-schema-floor.sh"
FIXTURES = ROOT / "crates" / "kaijutsu-kernel" / "src" / "kernel_db" / "floor"


class CheckSchemaFloor(unittest.TestCase):
    def check(self, *sql):
        with tempfile.TemporaryDirectory() as temporary:
            path = pathlib.Path(temporary) / "a b%?#.db"
            conn = sqlite3.connect(path)
            conn.execute("PRAGMA journal_mode = WAL")
            conn.executescript("\n".join((FIXTURES / name).read_text() for name in sql))
            conn.close()
            before = path.read_bytes()
            result = subprocess.run(["sh", str(SCRIPT), str(path)], capture_output=True, text=True)
            self.assertEqual(path.read_bytes(), before)
            return result.returncode, result.stdout.replace(str(path), "DB")

    def test_floor_databases_pass(self):
        for name in ("floor.sql", "floor_upgraded.sql"):
            with self.subTest(name):
                self.assertEqual(self.check(name), (0, "PASS DB\n"))

    def test_below_floor_databases_fail_for_their_reason(self):
        for name, reason in (
            ("missing_marker.sql", "the floor marker schema-floor-v1 is missing"),
            ("legacy_table.sql", "the old table casts is still there"),
        ):
            with self.subTest(name):
                code, output = self.check("floor.sql", f"below/{name}")
                self.assertEqual(code, 1, output)
                self.assertIn(f"FAIL DB: {reason}\n", output)


if __name__ == "__main__":
    unittest.main()
