"""The operator check gives each floor fixture the kernel's verdict.

Run with `python3 contrib/test_check_schema_floor.py`; needs sqlite3 3.37+.
The fixtures and the expected reasons are the ones the kernel's own tests
read (`kaijutsu-kernel`, `kernel_db/floor/`).
"""

import pathlib
import sqlite3
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "contrib" / "check-schema-floor.sh"
FIXTURES = ROOT / "crates" / "kaijutsu-kernel" / "src" / "kernel_db" / "floor"


def build(path, *sql):
    conn = sqlite3.connect(path)
    conn.execute("PRAGMA journal_mode = WAL")
    conn.executescript("\n".join(sql))
    conn.close()


def check(*paths):
    return subprocess.run(["sh", str(SCRIPT), *map(str, paths)], capture_output=True, text=True)


class CheckSchemaFloor(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.dir = pathlib.Path(temporary.name)
        self.floor = (FIXTURES / "floor.sql").read_text()

    def test_floor_databases_pass(self):
        for name in ("floor.sql", "floor_upgraded.sql"):
            with self.subTest(name):
                path = self.dir / f"{name}.db"
                build(path, (FIXTURES / name).read_text())
                before = path.read_bytes()
                result = check(path)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(result.stdout, f"PASS {path}\n")
                self.assertEqual(path.read_bytes(), before)

    def test_each_below_floor_sample_fails_for_its_reason(self):
        for line in (FIXTURES / "below.tsv").read_text().splitlines():
            name, base, reason = line.split("\t")
            with self.subTest(name):
                path = self.dir / f"{name}.db"
                delta = (FIXTURES / "below" / name).read_text()
                build(path, *([self.floor, delta] if base == "floor" else [delta]))
                before = path.read_bytes()
                result = check(path)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn(f"FAIL {path}: {reason}\n", result.stdout)
                self.assertNotIn("PASS", result.stdout)
                self.assertEqual(path.read_bytes(), before)

    def test_other_databases_are_skipped_and_one_failure_fails_the_run(self):
        auth, buffers, old, missing = (self.dir / n for n in ("auth.db", "buffers.db", "a b%?#.db", "no.db"))
        build(auth, "CREATE TABLE credentials (id INTEGER);")
        build(buffers, "CREATE TABLE file_buffers (id INTEGER);")
        build(old, self.floor, "DELETE FROM kernel_migrations;")
        result = check(auth, buffers, old, missing)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"SKIP {auth}: ", result.stdout)
        self.assertIn(f"SKIP {buffers}: ", result.stdout)
        self.assertIn(f"FAIL {old}: the floor marker", result.stdout)
        self.assertIn(f"FAIL {missing}: no such file", result.stdout)
        self.assertFalse(missing.exists())


if __name__ == "__main__":
    unittest.main()
