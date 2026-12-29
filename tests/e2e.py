#!/usr/bin/env python3
"""Exercise the actual ZIP in a private Linux namespace. No host sysfs or init.d."""
import argparse
import json
import os
from pathlib import Path
import select
import shutil
import struct
import subprocess as sp
import tempfile
import time
import zipfile

ROOT = Path(__file__).resolve().parents[1]


class Rpc:
    def __init__(self, process):
        self.p = process
        self.n = 0
        self.spoken = []

    def send(self, value):
        data = json.dumps(value, ensure_ascii=False).encode()
        self.p.stdin.write(struct.pack('<I', len(data)) + data)
        self.p.stdin.flush()

    def read(self, n):
        buf = b''
        while len(buf) < n:
            assert select.select([self.p.stdout], [], [], 12)[0], 'RPC timeout'
            block = os.read(self.p.stdout.fileno(), n - len(buf))
            assert block, 'unexpected EOF'
            buf += block
        return buf

    def receive(self):
        size, = struct.unpack('<I', self.read(4))
        assert 0 < size <= 4 << 20
        frame = json.loads(self.read(size))
        if 'method' in frame:
            assert frame['method'] == 'say' and frame['id'] > 0, frame
            text = frame['params']['text']
            assert 0 < len(text) <= 600
            self.spoken.append(text)
            self.send({'id': frame['id'], 'result': None})
            return None
        return frame

    def call(self, method, params=None):
        self.n += 1
        self.send({'method': method, 'id': self.n, 'params': params})
        while (frame := self.receive()) is None:
            pass
        assert frame['id'] == self.n and 'result' in frame, frame
        return frame['result']

    def action(self, name, step='', value=''):
        result = self.call('panel.action', dict(action=name, step=step, value=value))
        assert 0 < len(result.get('message', '')) <= 500 or 'prompt' in result, result
        return result

    def expect(self, word):
        if not self.spoken:
            assert self.receive() is None
        text = self.spoken.pop(0)
        assert word in text, text
        print('say:', text)

    def quiet(self):
        assert not self.spoken and not select.select([self.p.stdout], [], [], .25)[0], self.spoken


def put(base, **values):
    for key, value in values.items():
        (base / key).write_text(str(value) + '\n')


def check(root, emulator):
    pkg, data, etc = root / 'pkg', root / 'data', root / 'etc'
    bat = root / 'sys/class/power_supply/battery'
    chg = root / 'sys/class/ip2366_cls/ip2366_charger'
    for path in (pkg / 'data', data / 'opt', etc / 'init.d', bat, chg):
        path.mkdir(parents=True)
    target = 'armv7' if emulator else 'host'
    with zipfile.ZipFile(ROOT / f'dist/jarvis-plugin-{target}.zip') as z:
        assert z.testzip() is None and len(z.namelist()) == 6
        assert set(z.namelist()) == {'plugin', 'plugin.json', 'icon.svg', 'mode.sh', 'battery-guard', 'S96battery-guard'}
        z.extractall(pkg)
        for name in z.namelist():
            (pkg / name).chmod(0o700 if name == 'plugin' else 0o644)
    manifest = json.loads((pkg / 'plugin.json').read_bytes())
    assert manifest['api'] == 2 and 'say' in manifest['permissions']
    assert manifest['version'] == json.loads((ROOT / 'plugin.json').read_bytes())['version']
    assert len(manifest['actions']) <= 16
    if emulator:
        for name in ('plugin', 'battery-guard'):
            elf = (pkg / name).read_bytes()[:20]
            assert elf[:6] == b'\x7fELF\x01\x01' and elf[18:] == b'\x28\x00'
    put(bat, capacity=31, temp=410, status='Charging', current_now=764000, voltage_now=7346000)
    put(chg, charge_voltage=5, switch_charge=1)
    switch = lambda: int((chg / 'switch_charge').read_text())
    # /data is a symlink on Mango. BusyBox scripts must work with a cleared PATH.
    box = ['bwrap', '--unshare-all', '--die-with-parent', '--uid', '0', '--gid', '0',
           '--proc', '/proc', '--dev', '/dev', '--dir', '/tmp',
           '--bind', str(pkg), '/pkg', '--bind', str(root / 'sys'), '/sys',
           '--bind', str(data), '/bkupgrade/data', '--symlink', '/bkupgrade/data', '/data',
           '--bind', str(etc), '/etc', '--ro-bind', shutil.which('busybox'), '/bin/busybox',
           '--symlink', 'busybox', '/bin/sh', '--chdir', '/pkg/data', '--clearenv']
    if emulator:
        box += ['--ro-bind', str(Path(emulator).resolve()), '/bin/qemu']
    else:
        for lib in ('/lib', '/lib64'):
            if Path(lib).exists():
                box += ['--ro-bind', lib, lib]
    def command(cmd):
        return box + ['/bin/sh', '-c', '/bin/busybox --install -s /bin; exec /bin/env -i ' + cmd]
    prefix = '/bin/qemu ' if emulator else ''
    d = data / 'opt/battery-guard'
    init = etc / 'init.d/S96battery-guard'
    with sp.Popen(command(prefix + '/pkg/plugin'), stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0) as p:
        try:
            r = Rpc(p)
            settings = {s['key']: s['default'] for s in manifest['settings']}
            hello = r.call('init', {'api': 2, 'id': manifest['id'], 'info': {}, 'settings': settings})
            assert hello['api'] == 2 and [t['name'] for t in hello['tools']] == ['battery_status', 'battery_set_mode']
            assert all(isinstance(t['parameters']['required'], list) for t in hello['tools'])
            status = r.action('status')['message']
            print(target, status)
            assert all(t in status for t in ('31%', '41.0 °C', '+764 мА', '7.346 В', 'USB: 5 В', '45.0 °C'))
            assert r.call('command', 'какой ток зарядки') == status
            assert r.call('tool', {'name': 'battery_status', 'arguments': {}}) == status
            r.action('test-alert')
            r.expect('Проверка')
            assert switch() == 1
            r.call('command', 'заряди до ста')
            put(bat, current_now=-117000, status='Discharging')
            r.call('configure', {'temp_stop': 40})
            r.expect('заблокирована')
            assert switch() == 0
            status = r.action('status')['message']
            assert '-117 мА' in status and 'заблокирована' in status and 'Без лимита' in status
            r.call('configure', {'temp_stop': 40})
            r.quiet()
            put(bat, capacity=10)
            r.call('configure', {})
            r.expect('Критически')
            assert switch() == 0
            r.call('configure', {'temp_stop': 45})
            r.quiet()
            assert switch() == 1
            put(chg, charge_voltage=0)
            put(bat, temp=480, current_now='unknown', voltage_now='unknown')
            r.call('configure', {})
            r.quiet()
            status = r.action('status')['message']
            assert status.count('нет данных') == 2 and 'заблокирована' not in status and switch() == 1
            put(chg, charge_voltage=5)
            put(bat, temp=410, capacity=33, current_now=0, voltage_now=7400000)
            assert '0 мА' in r.action('status')['message']
            r.action('mode-street')
            assert (pkg / 'data/mode').read_text().strip() == 'street'
            prompt = r.action('install-daemon')['prompt']
            assert prompt['type'] == 'select' and len(prompt['label']) <= 120
            step = prompt['step']
            assert 'отменена' in r.action('install-daemon', step, 'cancel')['message']
            assert not d.exists() and not init.exists()
            def install():
                result = r.action('install-daemon', step, 'install')['message']
                print('installer:', result)
                return result
            if not emulator:
                # Refuse to overwrite unknown init scripts; a cancelled install is inert.
                init.write_text('# foreign')
                assert 'Чужой' in install() and init.read_text() == '# foreign'
                init.unlink()
                assert 'работает' in install()
                assert (d / 'mode').read_text().strip() == 'street'
                assert 'temp_stop=450' in (d / 'guard.conf').read_text()
                assert (d / 'installed-version').read_text().strip() == manifest['version']
                assert init.read_bytes() == (pkg / init.name).read_bytes() and os.access(init, os.X_OK)
                backups = list(d.glob('backup.*'))
                assert 'работает' in install() and list(d.glob('backup.*')) == backups
                assert 'Управляет: демон' in r.action('daemon-status')['message']
                # Trigger a failed update and verify actual rollback, not just error text.
                original = (pkg / init.name).read_bytes()
                # Fail only the new installed entry point, not the preflight stop helper.
                fault = b'if [ "$0" = /etc/init.d/S96battery-guard ] && [ "$1" = start ]; then exit 1; fi\n'
                (pkg / init.name).write_bytes(original.replace(b'#!/bin/sh\n', b'#!/bin/sh\n' + fault, 1))
                assert 'Ошибка установки' in install()
                (pkg / init.name).write_bytes(original)
                time.sleep(.25)
                assert init.read_bytes() == original and 'Управляет: демон' in r.action('daemon-status')['message']
                assert (d / 'mode').read_text().strip() == 'street'
            assert r.call('shutdown') is None
            assert p.wait(timeout=4) == 0
        finally:
            if p.poll() is None:
                p.kill()
    # Separate scope with an independent, running guard and blocked charge at startup.
    (pkg / 'battery-guard').chmod(0o755)
    put(bat, temp=460, capacity=4, current_now=-120000)
    put(chg, switch_charge=1)
    once = prefix + '/pkg/battery-guard -once -config /pkg/data/guard.conf -mode-file /pkg/data/mode -log /pkg/data/guard.log'
    sp.run(command(once + ' -dry-run'), check=True, stdout=sp.PIPE, timeout=6)
    assert switch() == 1
    run = sp.run(command(once), check=True, stdout=sp.PIPE, timeout=6, text=True)
    assert switch() == 0 and 'Критически' in run.stdout
    for voice in (False, True):
        # In the native run start the real daemon before launching the plugin.
        cmd = command(prefix + '/pkg/plugin')
        if not emulator:
            cmd[-1] = cmd[-1].replace('exec /bin/env', '/etc/init.d/S96battery-guard start; /bin/sleep 1; exec /bin/env')
        with sp.Popen(cmd, stdin=sp.PIPE, stdout=sp.PIPE, bufsize=0) as p:
            try:
                r = Rpc(p)
                r.call('init', {'api': 2, 'settings': {'thermal_voice': voice}})
                if voice:
                    r.expect('Критически')
                if not emulator:
                    assert 'Управляет: демон' in r.action('daemon-status')['message']
                r.quiet()
                assert switch() == 0
                r.call('shutdown')
                assert p.wait(timeout=4) == 0
            finally:
                if p.poll() is None:
                    p.kill()
    print(target + ': PASS')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--arm', metavar='QEMU_ARM_STATIC')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='guard-e2e-') as tmp:
        check(Path(tmp), args.arm)
