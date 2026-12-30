"""Incremental sync really reads only new rows, and concurrent CLI processes
do not drop each other's saved state."""

from __future__ import annotations

import os
import shutil
import socket
import subprocess
import uuid

import pytest

pytest.importorskip("cryptography")
from cryptography.fernet import Fernet

PG_PORT = int(os.environ.get("PYREVERSEETL_TEST_PG_PORT", "5439"))


def _port_open(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.settimeout(0.5)
        return sock.connect_ex(("127.0.0.1", port)) == 0


@pytest.fixture
def state_key(monkeypatch):
    monkeypatch.setenv("PYREVERSEETL_STATE_KEY", Fernet.generate_key().decode())


def test_two_processes_saving_state_keep_each_others_entries(tmp_path, state_key):
    from pyreverseetl.cli import CLIInterface

    path = str(tmp_path / "state.json")
    # Both loaded the empty state before either saved, like two CLI runs.
    first = CLIInterface(state_path=path)
    second = CLIInterface(state_path=path)
    first.create_workflow("wf-a", "A", "postgres", "a")
    second.create_workflow("wf-b", "B", "postgres", "b")

    assert set(CLIInterface(state_path=path).workflows) == {"wf-a", "wf-b"}
    assert (tmp_path / "state.json.lock").exists()


def _psql(sql: str) -> str:
    out = subprocess.run(
        ["psql", "-h", "127.0.0.1", "-p", str(PG_PORT), "-U", "postgres", "-d", "pyreverseetl_test",
         "-Atqc", sql],
        check=True,
        capture_output=True,
        text=True,
        env={**os.environ, "PGPASSWORD": "postgres"},
    )
    return out.stdout.strip()


@pytest.mark.skipif(
    not (_port_open(PG_PORT) and shutil.which("psql")),
    reason=f"needs Postgres on 127.0.0.1:{PG_PORT} (user/password postgres) and psql",
)
def test_incremental_activation_reads_only_new_rows(tmp_path, state_key):
    from pyreverseetl.cli import CLIInterface

    src = f"inc_src_{uuid.uuid4().hex[:8]}"
    dst = f"inc_dst_{uuid.uuid4().hex[:8]}"
    _psql(
        f"CREATE TABLE {src} (id INT PRIMARY KEY, name TEXT); "
        f"CREATE TABLE {dst} (id INT PRIMARY KEY, name TEXT); "
        f"INSERT INTO {src} VALUES (1, 'a'), (2, 'b'), (3, 'c');"
    )
    conn = {"host": "127.0.0.1", "port": PG_PORT, "database": "pyreverseetl_test",
            "username": "postgres", "password": "postgres"}
    try:
        cli = CLIInterface(state_path=str(tmp_path / "state.json"))
        cli.create_workflow("wf", "W", "postgres", src,
                            source_config={**conn, "incremental_column": "id"})
        cli.create_activation("act", "wf", "postgres", sync_mode="incremental",
                              destination_config={**conn, "table": dst, "upsert_key": "id"})

        first = cli.execute_activation("act")
        assert first["status"] == "success", first
        assert (first["rows_read"], first["incremental_cursor"]) == (3, "3")

        _psql(f"INSERT INTO {src} VALUES (4, 'd'), (5, 'e');")
        # A new process picks the cursor up from the state file.
        second = CLIInterface(state_path=str(tmp_path / "state.json")).execute_activation("act")
        assert (second["rows_read"], second["incremental_cursor"]) == (2, "5"), second

        third = CLIInterface(state_path=str(tmp_path / "state.json")).execute_activation("act")
        assert (third["rows_read"], third["incremental_cursor"]) == (0, "5"), third
        assert _psql(f"SELECT string_agg(id::text, ',' ORDER BY id) FROM {dst}") == "1,2,3,4,5"
    finally:
        _psql(f"DROP TABLE IF EXISTS {src}; DROP TABLE IF EXISTS {dst};")
