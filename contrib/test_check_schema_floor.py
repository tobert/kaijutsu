"""The operator check gives the verdicts the kernel and server give.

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

AUTH = """
CREATE TABLE principals (id BLOB PRIMARY KEY{username});
CREATE TABLE credentials (fingerprint TEXT PRIMARY KEY{role});
CREATE TABLE agent_enrollments (fingerprint TEXT PRIMARY KEY{enrolled});
"""
CURRENT = dict(
    username="",
    role=", role TEXT CHECK (role IN ('user', 'kaishd'))",
    enrolled=", enrolled_role TEXT",
)


class CheckSchemaFloor(unittest.TestCase):
    def check(self, *sql):
        with tempfile.TemporaryDirectory() as temporary:
            path = pathlib.Path(temporary) / "a b%?#.db"
            conn = sqlite3.connect(path)
            conn.execute("PRAGMA journal_mode = WAL")
            conn.executescript("\n".join(sql))
            conn.close()
            before = path.read_bytes()
            result = subprocess.run(["sh", str(SCRIPT), str(path)], capture_output=True, text=True)
            self.assertEqual(path.read_bytes(), before)
            return result.returncode, result.stdout.replace(str(path), "DB")

    def fixture(self, name):
        return (FIXTURES / name).read_text()

    def assertFails(self, verdict, reason):
        code, output = verdict
        self.assertEqual(code, 1, output)
        self.assertIn(f"FAIL DB: {reason}\n", output)
        self.assertIn("A database too old to open", output)

    def test_floor_databases_pass(self):
        for name in ("floor.sql", "floor_upgraded.sql"):
            with self.subTest(name):
                self.assertEqual(self.check(self.fixture(name)), (0, "PASS DB\n"))

    def test_below_floor_databases_fail_for_their_reason(self):
        for name, reason in (
            ("missing_marker.sql", "the floor marker schema-floor-v1 is missing"),
            ("legacy_table.sql", "the old table casts is still there"),
            ("missing_column.sql", "the column context_execution.rel_cwd is missing"),
        ):
            with self.subTest(name):
                verdict = self.check(self.fixture("floor.sql"), self.fixture(f"below/{name}"))
                self.assertFails(verdict, reason)

    def test_a_current_auth_db_passes(self):
        self.assertEqual(self.check(AUTH.format(**CURRENT)), (0, "PASS DB\n"))

    def test_an_old_auth_db_fails_for_its_reason(self):
        for change, reason in (
            (dict(username=", username TEXT"), "`principals` still has its `username` column"),
            (dict(role=""), "`credentials` has no `role` column that allows `kaishd`"),
            (dict(enrolled=""), "`agent_enrollments` has no `enrolled_role` column"),
        ):
            with self.subTest(reason):
                self.assertFails(self.check(AUTH.format(**{**CURRENT, **change})), reason)

    def test_an_empty_database_does_not_pass_in_silence(self):
        # A table made and dropped leaves a database with pages and no table.
        for sql in ("", "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT); DROP TABLE t;"):
            with self.subTest(sql):
                code, output = self.check(sql)
                self.assertEqual(code, 0, output)
                self.assertTrue(output.startswith("PASS DB: it holds no tables"), output)

    def test_every_reason_names_its_database(self):
        code, output = self.check(AUTH.format(username=", username TEXT", role="", enrolled=""))
        self.assertEqual(code, 1, output)
        self.assertEqual(len([line for line in output.splitlines() if line.startswith("FAIL DB: ")]), 3, output)


if __name__ == "__main__":
    unittest.main()
