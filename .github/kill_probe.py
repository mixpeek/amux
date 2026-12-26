"""A CLI in raw mode is SIGKILLed under its shell: does the terminal stay? tmux and rmux, two shells."""
import os, subprocess, tempfile, time

fake = os.path.abspath('e2e/chaos/bin/claude')
for kind in ('tmux', 'rmux'):
    d = tempfile.mkdtemp(prefix=f'kp-{kind}-', dir='/tmp')
    prog = '/usr/bin/tmux'
    if kind == 'rmux':
        prog = d + '/tmux'
        os.symlink(os.path.abspath('target/debug/rmux'), prog)
    env = {k: v for k, v in os.environ.items() if not k.startswith(('TMUX', 'RMUX'))}
    env.update(TMUX_TMPDIR=d, TERM='xterm-256color', FAKE_CLAUDE_LOG=d + '/log', FAKE_CLAUDE_RAW_LOG=d + '/raw')
    t = lambda *a: subprocess.run([prog, *a], env=env, capture_output=True, text=True)
    for shell in ('/bin/sh', '/bin/bash', ''):
        for how in ('typed', 'argv'):
            name = f"{shell.rsplit('/', 1)[-1] or 'default'}-{how}"
            if how == 'typed':
                t('new-session', '-d', '-s', name, *([shell] if shell else []))
                time.sleep(.5)
                t('send-keys', '-t', f'={name}:', '-l', f"exec 2>&1; '{fake}'")
                t('send-keys', '-t', f'={name}:', 'Enter')
            else:
                t('new-session', '-d', '-s', name, f"'{fake}'; exec {shell or '/bin/sh'}")
            time.sleep(2.5)
            pid = t('list-panes', '-t', f'={name}:', '-F', '#{pane_pid}').stdout.strip()
            kids = subprocess.run(['pgrep', '-P', pid, '-a'], capture_output=True, text=True).stdout.strip().replace('\n', ' ; ')
            subprocess.run(['pkill', '-9', '-P', pid])
            time.sleep(.3)
            a = t('has-session', '-t', f'={name}').returncode == 0
            t('send-keys', '-t', f'={name}:', '-l', 'stty sane')
            t('send-keys', '-t', f'={name}:', 'Enter')
            time.sleep(1)
            b = t('has-session', '-t', f'={name}').returncode == 0
            text = t('capture-pane', '-p', '-t', f'={name}:').stdout.strip().replace('\n', ' | ')[-160:]
            root = subprocess.run(['ps', '-o', 'stat=,args=', '-p', pid], capture_output=True, text=True).stdout.strip()
            print(f'{kind} {name:14} children [{kids[:90]}] stays after kill {a}, after stty {b} | root [{root[:60]}] | {text}', flush=True)
    t('kill-server')
