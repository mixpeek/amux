"""amux-remote attach over a real sshd on this machine, as a person on another one runs it."""
import fcntl, os, pty, re, select, struct, subprocess, sys, termios, time

run = lambda *a, **k: subprocess.run(a, check=k.pop('check', True), capture_output=True, text=True, **k)
home = run('getent', 'passwd', 'root').stdout.split(':')[5]
os.environ['HOME'] = home
os.makedirs(home + '/.ssh', 0o700, exist_ok=True)
os.makedirs('/run/sshd', exist_ok=True)
run('ssh-keygen', '-A')
if not os.path.exists(home + '/.ssh/id_ed25519'):
    run('ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', home + '/.ssh/id_ed25519')
open(home + '/.ssh/authorized_keys', 'a').write(open(home + '/.ssh/id_ed25519.pub').read())
os.chmod(home + '/.ssh/authorized_keys', 0o600)
subprocess.run(['/usr/sbin/sshd', '-p', '22', '-o', 'PermitRootLogin=prohibit-password'], check=True)
time.sleep(1)
open(home + '/.ssh/known_hosts', 'a').write(run('ssh-keyscan', '127.0.0.1').stdout)

tmux = home + '/.amux/shims/rmux/tmux'
os.makedirs(os.path.dirname(tmux), exist_ok=True)
if not os.path.lexists(tmux):
    os.symlink(os.path.abspath('target/debug/rmux'), tmux)
env = {k: v for k, v in os.environ.items() if not k.startswith(('TMUX', 'RMUX'))}
env.update(TERM='xterm-256color', USER='root', AMUX_SSH_HOST='127.0.0.1', AMUX_SSH_USER='root')
t = lambda *a: run(tmux, *a, env=env, check=False)
print(t('new-session', '-d', '-s', 'amux-w', '-x', '200', '-y', '50', '/bin/sh').stderr)
t('send-keys', '-t', '=amux-w:', '-l', 'echo shown-$((6*7))'); t('send-keys', '-t', '=amux-w:', 'Enter')
size = lambda: t('display-message', '-p', '-t', '=amux-w:', '#{window_width}x#{window_height}').stdout.strip()

bad = 0
for cc in ('0', '1'):
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe('./amux-remote', ['./amux-remote', 'attach', 'w'], dict(env, AMUX_CC=cc))
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 80, 0, 0))
    out, start, step, during = b'', time.time(), 0, ''
    while time.time() - start < 14:
        if select.select([fd], [], [], .2)[0]:
            try: d = os.read(fd, 65536)
            except OSError: break
            if not d: break
            out += d
        e = time.time() - start
        if step == 0 and e > 4: os.write(fd, f'echo typed-$((100+{cc}))\r'.encode()); step = 1
        if step == 1 and e > 7: during = size(); os.write(fd, b'\x02d'); step = 2
    text = re.sub(rb'\x1b\[[0-9;?]*[a-zA-Z]', b'', out).decode(errors='replace')
    checks = {'shows the worker': 'shown-42' in text, 'typing works': f'typed-10{cc}' in text, 'size kept': during == '200x50' == size(), 'worker goes on': t('has-session', '-t', '=amux-w').returncode == 0}
    for k, v in checks.items():
        print('ok  ' if v else 'FAIL', f'cc={cc}', k, '' if v else (during, size()))
        bad += not v
    if not all(checks.values()): print(text[-600:])
t('kill-session', '-t', '=amux-w')
sys.exit(bool(bad))
