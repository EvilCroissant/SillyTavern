"""Exercise endpoints added to develop and compatibility paths used by existing installs."""
import re
from urllib.parse import urlsplit


def compare_rebuild(node_args, rust_args, baseline, temp, env):
    from parity import ROOT, https_upstream_fixture, model_fixture, multipart_form, running, snapshot

    directory = temp / 'rebuild-cases'
    host = 'api.fish.audio'
    count = failures = 0
    with https_upstream_fixture(directory, (host,)) as https, model_fixture() as local:
        proxy, ca, _, replies, trace = https
        address, local_replies, local_trace = local
        env = dict(env, NODE_EXTRA_CA_CERTS=str(ca), SILLYTAVERN_UPLOADS_MAXFILESIZEMB='1',
                   SILLYTAVERN_EXTENSIONS_MODELS_AUTODOWNLOAD='false')
        commands = []
        for name, command, flag in [('node', node_args, '--dataRoot'), ('rust', rust_args, '--data-root')]:
            command = command.copy()
            command[command.index(flag) + 1] = directory / name
            commands.append(command + ['--requestProxyEnabled', 'true', '--requestProxyUrl', proxy,
                                       '--requestProxyBypass', '127.0.0.1'])
        with (running('Node migration', commands[0], baseline, temp, env) as node,
              running('Rust migration', commands[1], ROOT, temp, env) as rust):
            def check(label, path, body, status, headers=None):
                nonlocal count, failures
                count += 1
                values = []
                for server in (node, rust):
                    trace.clear()
                    local_trace.clear()
                    raw = server.send('POST', path, body, headers)
                    values.append((snapshot(raw), raw[1].get('X-Provider-Status'), trace.copy(), local_trace.copy()))
                if values[0] != values[1] or values[0][0]['status'] != status:
                    failures += 1
                    print(f'FAIL {label}: {values!r}', flush=True)
                else:
                    print(f'PASS {label}', flush=True)

            startup = (baseline / 'src/server-startup.js').read_text()
            redirects = re.findall(r"^    redirect\('([^']+)', '([^']+)'\)", startup, re.MULTILINE)
            assert len(redirects) >= 50
            for source, destination in redirects:
                check(f'legacy redirect {source} to {destination}', source.replace(':folder', 'test'), {}, 308)
            check('legacy redirect as HTML', '/getchat', {}, 308, {'Accept': 'text/html'})
            upload = b'{"chat_metadata":{}}\n{"name":"Test","mes":"' + b'a' * (1024 * 1024) + b'"}'
            payload, headers = multipart_form((), upload, 'chat.jsonl', 'application/octet-stream')
            check('configured upload size', '/api/chats/group/import', payload, 413, headers)
            provider = '/api/provider-request/send'
            endpoint = {'url': address + '/v1/test'}
            check('provider address required', provider, {}, 400)
            check('provider host key required', provider, endpoint, 400)
            check('provider reserves auth headers', provider, endpoint | {'headers': {'Authorization': 'invalid'}}, 400)
            check('provider GET body rejected', provider, endpoint | {'method': 'GET', 'body': {}}, 400)
            fish = '/api/speech/fish-audio/'
            check('Fish Audio key required', fish + 'voices', {}, 400)
            for key in ('api_key_fish_audio', 'api_key_custom_openai_sd', 'api_key_host_' + urlsplit(address).netloc):
                for server in (node, rust):
                    assert server.send('POST', '/api/secrets/write', {'key': key, 'value': 'synthetic-fixture'})[0] == 200
            local_replies['/v1/test'] = (202, {'Content-Type': 'application/octet-stream'}, b'provider')
            check('provider POST status and JSON', provider, endpoint | {'body': {'text': '中文'}}, 200)
            check('provider GET custom header', provider, endpoint | {'method': 'GET', 'auth': {'mode': 'header', 'name': 'x-api-key'}}, 200)
            local_replies['/v1/test'] = (401, {'Content-Type': 'text/plain'}, b'rejected synthetic-fixture')
            check('provider upstream rejection and redaction', provider, endpoint, 502)
            local_replies['/v1/test'] = (307, {'Location': '/v1/other'}, b'')
            check('provider redirects rejected', provider, endpoint, 502)
            images = '/api/sd/custom-openai/'
            local_replies['/models'] = (200, {}, {'data': [{'id': 'one', 'type': 'image'}, {'id': 'text', 'type': 'text'}]})
            check('custom image model list', images + 'models', {'url': address}, 200)
            local_replies['/images/generations'] = (200, {}, {'data': [{'b64_json': 'R0lG'}]})
            check('custom image base64 and YAML parameters', images + 'generate', {'url': address, 'custom_params': 'n: 2'}, 200)
            local_replies['/images/generations'] = (200, {}, {'data': [{'url': address + '/image.jpg'}]})
            local_replies['/image.jpg'] = (200, {}, b'\xff\xd8\xff')
            check('custom image URL response', images + 'generate', {'url': address}, 200)
            replies[host, '/model'] = (200, {}, {'items': [{'_id': 'a', 'type': 'tts', 'title': '中文', 'state': 'trained'},
                                                             {'_id': 'b', 'type': 'tts', 'state': 'pending'}], 'has_more': True})
            check('Fish Audio pagination and filtering', fish + 'voices', {}, 200)
            replies[host, '/model'] = (429, {'Retry-After': '12'}, b'ignored')
            check('Fish Audio rate limit', fish + 'voices', {}, 429)
            check('Fish Audio empty text', fish + 'synthesize', {}, 400)
            speech = {'text': '测试', 'reference_id': 'voice_1'}
            replies[host, '/v1/tts'] = (200, {'Content-Type': 'audio/mp3'}, b'mp3')
            check('Fish Audio MP3 stream', fish + 'synthesize', speech, 200)
            replies[host, '/v1/tts'] = (200, {'Content-Type': 'audio/mp3'}, b'')
            check('Fish Audio empty stream', fish + 'synthesize', speech, 502)
            replies[host, '/v1/tts'] = (401, {}, b'ignored')
            check('Fish Audio key rejected', fish + 'synthesize', speech, 400)
    print(f'{count-failures}/{count} migration cases matched', flush=True)
    return bool(failures)
