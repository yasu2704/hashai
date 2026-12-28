"""Exercise the live doctor through an installed loader in a private real Fish PTY."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def check(binary, fish, fake_codex, name, setup, expected, key="ctrl-x", enabled=True):
    with tempfile.TemporaryDirectory(prefix="hashai-fish-doctor-") as tmp:
        home = Path(tmp)
        env = dict(
            os.environ, HOME=tmp, XDG_CONFIG_HOME=str(home / "config"),
            XDG_DATA_HOME=str(home / "data"), XDG_CACHE_HOME=str(home / "cache"),
            XDG_STATE_HOME=str(home / "state"), HASHAI_CODEX_BIN=fake_codex,
            HASHAI_DOCTOR_FISH_BIN=fish, HASHAI_KEYBINDING=key,
            HASHAI_TRIGGER_ENABLED=str(enabled).lower(),
        )
        subprocess.run([binary, "integration", "install", "--shell", "fish"],
                       env=env, cwd=home, check=True, capture_output=True)
        config = home / "config/fish/config.fish"
        config.write_text(setup + "\n", encoding="utf-8")
        result = subprocess.run([binary, "doctor", "--live", "--format", "json", "--shell", "fish"],
                                env=env, cwd=home, check=True, capture_output=True)
        report = {c["id"]: c for c in json.loads(result.stdout)["checks"]}
        binding = report["keybinding"]
        assert binding["status"] == expected[0], (name, binding)
        assert expected[1] in binding["message"], (name, binding)
        assert all(s not in binding["message"] for s in ("before", "unchanged")), (name, binding)
        active = report["integration.startup_activation"]
        assert (active["message"] == "current-and-active") == (enabled and expected[0] == "PASS"), (name, active)
        assert b"PRIVATE_FIXTURE" not in result.stdout, name


def main():
    binary, fish, fake_codex = sys.argv[1:]
    binary = str(Path(binary).resolve())
    owner = "__hashai_fish_replace_buffer"
    cases = [
        ("other key only", rf"""bind --user -e -M default \cx; bind --user -e -M insert \cx
bind -M default \cg {owner}; bind -M insert \cg {owner}""", ("WARN", "no user binding")),
        ("default only", r"bind --user -e -M insert \cx", ("WARN", "no user binding")),
        ("insert only", r"bind --user -e -M default \cx", ("WARN", "no user binding")),
        ("foreign", r"bind -M default \cx 'echo PRIVATE_FIXTURE'", ("WARN", "another binding")),
        ("lookalike", rf"bind -M insert \cx {owner}_extra", ("WARN", "another binding")),
        ("command argument", rf"bind -M insert \cx 'echo {owner}'", ("WARN", "another binding")),
        ("command sequence", rf"bind -M insert \cx {owner} forward-char", ("WARN", "another binding")),
        ("mode switch", rf"bind -M default -m insert \cx {owner}", ("WARN", "another binding")),
        ("preset survives", r"bind --preset -M default \cx forward-char", ("PASS", "after startup")),
        ("Ctrl-G", "", ("PASS", "after startup"), "ctrl-g"),
        ("truncated bind query", "set -g fish_read_limit 12",
         ("WARN", "probe reported incomplete default-map query")),
        ("incomplete probe", "functions -e __hashai_fish_replace_buffer",
         ("WARN", "probe reported integration function unavailable")),
        ("ambiguous report", r"printf '\nHASHAI_FISH_POST:owner,owner\n'", ("WARN", "inconclusive")),
        ("disabled foreign", r"bind -M default \cx forward-char", ("PASS", "not Hashai-owned"), "ctrl-x", False),
        ("disabled owner", rf"bind -M insert \cx {owner}", ("WARN", "Hashai-owned"), "ctrl-x", False),
    ]
    # Finish activation before installing each override. A diagnostic that
    # re-sources the consumed one-shot loader would erase this state.
    for name, setup, expected, *options in cases:
        check(binary, fish, fake_codex, name, "emit fish_prompt\n" + setup, expected, *options)

    # A removed loader callback does not mean all first-prompt hooks ran.
    check(binary, fish, fake_codex, "user first-prompt hook", r"""
functions -e __hashai_fish_loader_activate
function fixture_override --on-event fish_prompt
    bind -M default \cx forward-char
end""", ("WARN", "another binding"))


if __name__ == "__main__":
    main()
