#!/usr/bin/env python3
"""Exercise the shipped build script in a tiny real Cargo worktree, sharing the bounded target."""
import json
import os
import pwd
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[1]

# In a push hook git's own variables name the repository being pushed. With them
# set, `git init` here rewrites THAT repository's settings: on 2026-12-23 a run by
# hand made the shared checkout bare for a moment, under every worker.
for _k in [k for k in os.environ if k.startswith('GIT_') and k not in ('GIT_SSH_COMMAND', 'GIT_EXEC_PATH')]:
    del os.environ[_k]


def own_line(root):
    """An environment with its own home, so these tiny builds stand in no line. In
    the shared one they waited behind real builds until the test's time ran out."""
    # The account's home, not $HOME: the push hook gives each script test an empty
    # one, and with no Rust tools in it both of these failed wherever it ran them.
    real = Path(pwd.getpwuid(os.getuid()).pw_dir)
    (root / 'home').mkdir()
    return dict(os.environ, HOME=str(root / 'home'), AMUX_CARGO_LOAD_PER_CORE='1.0', AMUX_CARGO_MAX_CONCURRENT='1',
                CARGO_HOME=os.environ.get('CARGO_HOME') or str(real / '.cargo'),
                RUSTUP_HOME=os.environ.get('RUSTUP_HOME') or str(real / '.rustup'))


class CargoWorktreeProvenance(unittest.TestCase):
    def build_script(self, crate):
        """The shipped build script, with what it reads."""
        shutil.copyfile(REPO / 'crates/amux-server/build_script.rs', crate / 'build.rs')
        (crate / 'src/db').mkdir(parents=True, exist_ok=True)
        shutil.copyfile(REPO / 'crates/amux-server/src/db/migration_files.rs', crate / 'src/db/migration_files.rs')
        (crate / 'migrations').mkdir(exist_ok=True)
        (crate / 'migrations/0001_first.sql').write_text('SELECT 1;\n')

    def test_a_checkout_never_gets_anothers_build_script_or_migrations(self):
        """2026-12-23: checkouts share one target, and one whose files were older
        than the other's last build got the other's compiled script and output."""
        with tempfile.TemporaryDirectory(prefix='amux-provenance-test-') as temp:
            root = Path(temp).resolve()
            env = dict(own_line(root),
                       CARGO_BUILD_JOBS='2', CARGO_TARGET_DIR=str(root / 'target'))
            sides = {}
            for name in ('a', 'b'):
                crate = root / name / 'crates/probe'
                (crate / 'src').mkdir(parents=True)
                (root / name / 'Cargo.toml').write_text('[workspace]\nmembers=["crates/probe"]\nresolver="2"\n')
                (crate / 'Cargo.toml').write_text('[package]\nname="amux-provenance-sides"\nversion="0.0.0"\nedition="2021"\n')
                (crate / 'src/lib.rs').write_text(
                    'pub struct Migration { pub version: i64, pub name: &\'static str, pub sql: &\'static str }\n'
                    'include!(concat!(env!("OUT_DIR"), "/timestamped_migrations.rs"));\n'
                    '#[test] fn names() { for m in TIMESTAMPED { println!("has {} {}", m.version, m.name); } }\n')
                self.build_script(crate)
                # The two scripts differ too, as an old and a new checkout's do.
                script = crate / 'build.rs'
                script.write_text(script.read_text().replace('fn main() {', f'fn main() {{\n    println!("cargo:rustc-env=PROBE_SIDE={name}");', 1))
                (crate / 'src/lib.rs').write_text((crate / 'src/lib.rs').read_text() + '#[test] fn side() { println!("side {}", env!("PROBE_SIDE")); }\n')
                (crate / f'migrations/2026122300000{len(sides)}_of_{name}.sql').write_text('SELECT 1;\n')
                subprocess.run(['git', 'init', '-q', str(root / name)], check=True)
                # Files older than any build: file time alone cannot tell the two apart.
                for f in (root / name).rglob('*'):
                    if f.is_file() and '.git' not in f.parts:
                        os.utime(f, (1_700_000_000, 1_700_000_000))
                sides[name] = root / name
            for name in ('a', 'b', 'a', 'b'):
                r = subprocess.run(['bash', str(REPO / 'scripts/safe-cargo.sh'), 'test', '-p', 'amux-provenance-sides',
                                    '--lib', '--', '--nocapture', '--test-threads=1'], cwd=sides[name], env=env, text=True,
                                   capture_output=True, timeout=1800)
                self.assertEqual(r.returncode, 0, r.stderr[-2000:])
                self.assertIn(f'side {name}', r.stdout, f'checkout {name} ran the other build script')
                self.assertIn(f'_of_{name}', r.stdout, f'checkout {name} did not embed its own migration')
                self.assertNotIn('_of_' + ('b' if name == 'a' else 'a'), r.stdout, f'checkout {name} embedded the other migration')

    def test_a_commit_that_changes_no_source_compiles_only_the_binarys_name(self):
        """The build script stamped the commit, so each one compiled the library and its tests
        again: 131 s for a docs commit (2026-12-26)."""
        with tempfile.TemporaryDirectory(prefix='amux-provenance-test-') as temp:
            root = Path(temp)
            repo = root / 'repo'
            env = dict(own_line(root), GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull,
                       GIT_AUTHOR_NAME='Fixture', GIT_AUTHOR_EMAIL='fixture@example.test',
                       GIT_COMMITTER_NAME='Fixture', GIT_COMMITTER_EMAIL='fixture@example.test',
                       CARGO_BUILD_JOBS='2')
            env.pop('AMUX_SOURCE_COMMIT', None)

            def run(args, cwd=repo):
                return subprocess.run(args, cwd=cwd, env=env, text=True,
                                      capture_output=True, check=True, timeout=300).stdout

            subprocess.run(['git', 'init', '-q', '-b', 'main', str(repo)], env=env, check=True)
            crate = repo / 'crates/probe'
            (crate / 'src').mkdir(parents=True)
            (repo / 'Cargo.toml').write_text('[workspace]\nmembers=["crates/probe"]\nresolver="2"\n[profile.deploy]\ninherits="release"\n')
            (repo / '.gitignore').write_text('Cargo.lock\ntarget\n')
            (crate / 'Cargo.toml').write_text('[package]\nname="amux-provenance-probe"\nversion="0.0.0"\nedition="2021"\n')
            (crate / 'src/lib.rs').write_text('pub fn f() {}\n')
            (crate / 'src/main.rs').write_text('fn main() { println!("{}", option_env!("AMUX_SOURCE_COMMIT").unwrap_or("unknown")); }\n')
            self.build_script(crate)
            run(['git', 'add', '.']); run(['git', 'commit', '-qm', 'base'])
            worktree = root / 'worktree'
            run(['git', 'worktree', 'add', '-q', '--detach', str(worktree), 'HEAD'])

            def head():
                return run(['git', 'rev-parse', 'HEAD'], worktree).strip()

            def build(*args):
                """((library fresh, binary fresh), what the binary says, its bytes)"""
                output = run(['bash', str(REPO / 'scripts/safe-cargo.sh'), 'build', '-p', 'amux-provenance-probe',
                              '--message-format=json', *args], worktree)
                events = [json.loads(line) for line in output.splitlines() if line.startswith('{')]
                fresh = {e['target']['kind'][0]: e['fresh'] for e in events if e.get('reason') == 'compiler-artifact'}
                exe = next(e['executable'] for e in events if e.get('executable'))
                return (fresh['lib'], fresh['bin']), run([exe]).strip(), Path(exe).read_bytes()

            fresh, said, _ = build()
            self.assertEqual((fresh, said), ((False, False), head()))
            self.assertEqual(build()[0], (True, True), 'an unchanged checkout was built again')
            run(['git', 'commit', '--allow-empty', '-qm', 'docs only'], worktree)
            fresh, said, _ = build()
            self.assertEqual((fresh, said), ((True, False), head()), 'a commit compiled the library again, or the binary kept the old name')
            (worktree / 'crates/probe/src/lib.rs').write_text('pub fn f() {}\npub fn g() {}\n')
            self.assertEqual(build()[1], head() + '-dirty')
            run(['git', 'commit', '-qam', 'source'], worktree)

            # The builder's deploy build names nothing: the same source is the same bytes at any commit.
            env['AMUX_CARGO_DEPLOY_TURN'] = '1'
            _, said, first = build('--profile', 'deploy')
            self.assertEqual(said, 'unknown')
            run(['git', 'commit', '--allow-empty', '-qm', 'docs again'], worktree)
            fresh, _, second = build('--profile', 'deploy')
            self.assertEqual(fresh, (True, True), 'a commit with no source change compiled a deploy')
            self.assertEqual(first, second)

if __name__ == '__main__':
    unittest.main()
