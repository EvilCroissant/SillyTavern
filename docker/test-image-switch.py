"""Run develop → rebuild → develop on one set of disposable Docker volumes."""

import argparse
from contextlib import ExitStack, contextmanager
from http.cookiejar import CookieJar
import json
import subprocess
import time
from urllib.error import HTTPError, URLError
from urllib.request import HTTPCookieProcessor, ProxyHandler, Request, build_opener
from uuid import uuid4


ROOT = '/home/node/app'
MOUNTS = ('config', 'data', 'plugins', 'public/scripts/extensions/third-party')
CHAT = {'avatar_url': 'switch.png', 'file_name': '中文聊天'}
PROFILE = 'switch-test'
PRESET = '原预设'
WORLD = {'entries': {'0': {'uid': 0, 'content': '世界书 🌍'}}}


def docker(*args):
    return subprocess.check_output(['docker', *args], text=True, timeout=120).strip()


@contextmanager
def server(image, mounts):
    container = docker('run', '-d', '--hostname', 'sillytavern', '-p', '127.0.0.1::8000',
                       '--add-host', 'host.docker.internal:host-gateway',
                       '--health-cmd', 'node src/healthcheck.js', '--health-interval', '2s',
                       '-e', 'SILLYTAVERN_ENABLEUSERACCOUNTS=true',
                       '-e', 'SILLYTAVERN_ENABLESERVERPLUGINS=true',
                       '-e', 'SILLYTAVERN_ENABLESERVERPLUGINSAUTOUPDATE=false',
                       '-e', 'SILLYTAVERN_HEARTBEATINTERVAL=2',
                       '-e', 'SILLYTAVERN_EXTENSIONS_MODELS_AUTODOWNLOAD=false', *mounts, image)
    try:
        url = 'http://' + docker('port', container, '8000/tcp')
        probe = build_opener(ProxyHandler({}))
        for _ in range(90):
            state = docker('inspect', '-f', '{{.State.Health.Status}}', container)
            if state == 'healthy':
                # develop can report a recent heartbeat from the previous image
                # before its own HTTP listener has started.
                try:
                    with probe.open(url + '/csrf-token', timeout=2):
                        break
                except HTTPError:
                    raise
                except (ConnectionError, TimeoutError, URLError):
                    pass
            time.sleep(1)
        else:
            raise RuntimeError(f'{image} did not become healthy and accept HTTP requests')
        docker('exec', container, 'node', 'src/healthcheck.js')
        yield container, url
    finally:
        try:
            docker('stop', container)
        finally:
            docker('rm', '-f', container)


class Client:
    def __init__(self):
        self.http = build_opener(ProxyHandler({}), HTTPCookieProcessor(CookieJar()))
        self.csrf = ''

    def connect(self, url):
        self.url = url
        self.csrf = self.call('/csrf-token')['token']

    def call(self, path, payload=None):
        body = json.dumps(payload).encode() if payload is not None else None
        request = Request(self.url + path, data=body,
                          headers={'Content-Type': 'application/json', 'X-CSRF-Token': self.csrf})
        with self.http.open(request, timeout=20) as response:
            data = response.read()
            if data and response.headers.get_content_type() == 'application/json':
                return json.loads(data)
            return data


def create_fixture(client, password):
    client.call('/login')
    login = {'handle': PROFILE, 'password': password}
    client.call('/api/users/create', {**login, 'name': '迁移测试', 'admin': False})
    client.call('/api/users/login', login)
    client.call('/api/users/logout', {})
    client.connect(client.url)
    client.call('/api/users/login', login)
    settings = json.loads(client.call('/api/settings/get', {})['settings'])
    settings['username'] = '迁移测试'
    settings.setdefault('extension_settings', {})['switch_marker'] = {'keep': [1, '中文', None]}
    client.call('/api/settings/save', settings)
    client.call('/api/worldinfo/edit', {'name': 'switch', 'data': WORLD})
    client.call('/api/presets/save', {'apiId': 'openai', 'name': PRESET, 'preset': {'temperature': 0.71}})
    client.call('/api/secrets/write', {'key': 'api_key_claude', 'value': 'synthetic-fixture-only'})
    messages = [{'chat_metadata': {'integrity': 'switch', 'custom': [1, None]}},
                {'name': 'User', 'is_user': True, 'mes': '旧消息 🥐', 'extra': {'key': '保留'}}]
    client.call('/api/chats/save', {**CHAT, 'chat': messages})
    return messages


def verify(client, messages):
    assert client.call('/api/users/me')['handle'] == PROFILE
    assert client.call('/api/plugins/switch/echo', {'text': '插件测试'}) == {
        'handle': PROFILE, 'text': '插件测试', 'started': True,
    }
    assert client.call('/api/chats/get', CHAT) == messages
    assert client.call('/api/worldinfo/get', {'name': 'switch'}) == WORLD
    assert client.call('/api/secrets/read', {})['api_key_claude']
    catalog = client.call('/api/settings/get', {})
    settings = json.loads(catalog['settings'])
    assert settings['username'] == '迁移测试'
    assert settings['extension_settings']['switch_marker'] == {'keep': [1, '中文', None]}
    index = catalog['openai_setting_names'].index(PRESET)
    assert json.loads(catalog['openai_settings'][index])['temperature'] == 0.71
    assert any(c['avatar'] == 'switch.png' for c in client.call('/api/characters/all', {}))
    for scope in ('global', 'local'):
        assert client.call(f'/scripts/extensions/third-party/{scope}/index.js') == scope.encode()


def fingerprint(container):
    return docker('exec', container, 'sha256sum', 'config/config.yaml', 'data/cookie-secret.txt',
                  f'data/{PROFILE}/characters/switch.png', f'data/{PROFILE}/secrets.json',
                  f'data/{PROFILE}/settings.json', f'data/{PROFILE}/OpenAI Settings/{PRESET}.json',
                  f'data/{PROFILE}/worlds/switch.json', 'plugins/switch.cjs')


def roundtrip(develop, rebuild, mounts):
    # Populate the original plugin volume before either server starts.
    plugin = """
        let started = false;
        process.serverEvents.on('server-started', () => { started = true; });
        exports.info = { id: 'switch', name: 'Switch', description: 'Image test' };
        exports.init = async router => {
            router.post('/echo', (req, res) => res.json({
                handle: req.user.profile.handle, text: req.body.text, started,
            }));
        };
    """
    docker('run', '--rm', *mounts, '--entrypoint', 'sh', develop,
           '-ec', 'printf "%s" "$1" > plugins/switch.cjs', 'sh', plugin)
    client = Client()
    password = uuid4().hex
    with server(develop, mounts) as (container, url):
        client.connect(url)
        messages = create_fixture(client, password)
        docker('exec', container, 'sh', '-ec', '''
            cp default/content/default_Seraphina.png data/switch-test/characters/switch.png
            mkdir -p public/scripts/extensions/third-party/global data/switch-test/extensions/local
            printf global > public/scripts/extensions/third-party/global/index.js
            printf local > data/switch-test/extensions/local/index.js
        ''')
        verify(client, messages)
        before = fingerprint(container)
        print('PASS develop created and read the profile', flush=True)
    with server(rebuild, mounts) as (container, url):
        client.connect(url)
        verify(client, messages)
        assert fingerprint(container) == before
        fresh = Client()
        fresh.connect(url)
        fresh.call('/api/users/login', {'handle': PROFILE, 'password': password})
        assert fresh.call('/api/users/me')['handle'] == PROFILE
        messages.append({'name': 'User', 'is_user': True, 'mes': 'Rust 追加'})
        client.call('/api/chats/save', {**CHAT, 'chat': messages})
        verify(client, messages)
        print('PASS rebuild preserved the files and login, then appended a message', flush=True)
    with server(develop, mounts) as (container, url):
        client.connect(url)
        verify(client, messages)
        assert fingerprint(container) == before
        print('PASS develop read the updated chat and original files after rollback', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--develop', required=True)
    parser.add_argument('--rebuild', required=True)
    args = parser.parse_args()
    with ExitStack() as cleanup:
        mounts = []
        for target in MOUNTS:
            volume = docker('volume', 'create', 'st-switch-' + uuid4().hex)
            cleanup.callback(docker, 'volume', 'rm', volume)
            mounts.extend(['-v', f'{volume}:{ROOT}/{target}'])
        roundtrip(args.develop, args.rebuild, mounts)


if __name__ == '__main__':
    main()
