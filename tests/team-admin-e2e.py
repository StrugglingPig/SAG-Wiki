#!/usr/bin/env python3
"""End-to-end check of the Team administration console and the team agent plane.

Starts a real service, bootstraps the administrator password through the local
core protocol, then drives the same HTTP calls the `/admin` page makes: sign in,
create a team, create and revoke keys, exercise the team key over MCP and HTTP,
and read the audit trail.
"""
import argparse, importlib.util, json, os, socket, subprocess, sys, tempfile, urllib.error, urllib.request, uuid
from pathlib import Path

spec = importlib.util.spec_from_file_location('fixture', Path(__file__).with_name('local-jev-e2e.py'))
helpers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helpers)

ADMIN_PASSWORD = 'acceptance-admin-password'


def free_port():
    with socket.socket() as probe:
        probe.bind(('0.0.0.0', 0))
        return probe.getsockname()[1]


def run(binary, data):
    port = free_port()
    url = f'http://127.0.0.1:{port}'
    env = {**os.environ, 'SAG_DATA_DIR': str(data), 'SAG_DESKTOP_DATA_DIR': str(data)}

    def cli(*args):
        completed = subprocess.run([binary, *args], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=90)
        assert completed.returncode == 0, completed.stderr
        return completed.stdout.strip()

    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def request(route, body=None, token='', admin_token='', expected=200, raw_body=None, content_type='application/json', method=None):
        headers = {}
        if body is not None or raw_body is not None:
            headers['Content-Type'] = content_type
        if token:
            headers['Authorization'] = 'Bearer ' + token
        if admin_token:
            headers['X-Sag-Admin-Token'] = admin_token
        data = raw_body.encode() if isinstance(raw_body, str) else (raw_body if raw_body is not None else (json.dumps(body).encode() if body is not None else None))
        call = urllib.request.Request(url + route, data=data, headers=headers, method=method)
        try:
            response = opener.open(call, timeout=20)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            payload = response.read()
            assert response.status == expected, (route, response.status, payload[:400])
            return response, payload

    def admin(route, body=None, admin_token='', expected=200, method=None):
        headers = {'Content-Type': 'application/json'}
        if admin_token:
            headers['X-Sag-Admin-Token'] = admin_token
        call = urllib.request.Request(
            url + route,
            data=json.dumps(body).encode() if body is not None else None,
            headers=headers,
            method=method,
        )
        try:
            response = opener.open(call, timeout=20)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            payload = response.read()
            assert response.status == expected, (route, response.status, payload[:400])
            return json.loads(payload) if payload else {}

    def mcp(secret, tool, arguments):
        headers = {
            'Authorization': 'Bearer ' + secret,
            'accept': 'application/json, text/event-stream',
            'Content-Type': 'application/json',
        }
        initialize = {'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {
            'protocolVersion': '2025-11-25', 'capabilities': {}, 'clientInfo': {'name': 'acceptance', 'version': '1'}}}
        call = urllib.request.Request(url + '/mcp', data=json.dumps(initialize).encode(), headers=headers)
        with opener.open(call, timeout=20) as response:
            version = json.loads(response.read())['result']['protocolVersion']
        headers['MCP-Protocol-Version'] = version
        call = urllib.request.Request(url + '/mcp', data=json.dumps({'jsonrpc': '2.0', 'method': 'notifications/initialized'}).encode(), headers=headers)
        with opener.open(call, timeout=20):
            pass
        if tool == 'tools/list':
            body = {'jsonrpc': '2.0', 'id': 2, 'method': 'tools/list'}
        else:
            body = {'jsonrpc': '2.0', 'id': 2, 'method': 'tools/call', 'params': {'name': tool, 'arguments': arguments}}
        call = urllib.request.Request(url + '/mcp', data=json.dumps(body).encode(), headers=headers)
        with opener.open(call, timeout=60) as response:
            return json.loads(response.read())

    cli('api', 'start', '--host', '127.0.0.1', '--port', str(port))
    cli('api', 'web', 'start', '--host', '127.0.0.1', '--port', str(port))
    with helpers.CoreClient(data) as wire:
        wire.call('team', {'action': {'action': 'set_admin_password', 'password': ADMIN_PASSWORD}})

    # The administration page must be rendered by the browser, not downloaded.
    _, page = request('/admin', expected=200)
    html = page.decode('utf-8')
    assert 'data-sag-admin' in html, 'the admin page needs its own marker'
    assert '<div id="app">' in html, 'the admin page must ship the web bundle'

    # A wrong password is refused and the session stays closed.
    admin('/admin/session', {'password': 'wrong password'}, expected=401)
    session = admin('/admin/session', {'password': ADMIN_PASSWORD})
    token = session['token']
    assert session['expires_at'] > 0

    # The management API stays closed without the session token.
    admin('/admin/api/teams', expected=401)
    assert admin('/admin/api/teams', admin_token=token)['teams'] == []

    # Creating a team returns a server generated UUID and a working directory.
    team = admin('/admin/api/teams', {'name': '验收团队'}, admin_token=token)
    team_id = team['id']
    assert len(team_id) == 36 and team_id.count('-') == 4, team_id
    assert team['root'].endswith(team_id), team
    assert Path(team['root']).is_dir(), 'the team working directory must exist'
    assert team['status'] == 'active'

    # A team key is shown once and the list never repeats the secret.
    created = admin(f'/admin/api/teams/{team_id}/keys', {
        'name': 'agent', 'permissions': {'read': True, 'write': True, 'delete': True}}, admin_token=token)
    secret = created['key']
    assert secret.startswith('sagt_'), secret
    assert created['permissions'] == {'read': True, 'write': True, 'delete': True}
    listed = admin(f'/admin/api/teams/{team_id}/keys', admin_token=token)['keys']
    assert len(listed) == 1
    assert 'key' not in listed[0], 'the key list must never repeat the secret'
    head, _, tail = listed[0]['prefix'].partition('…')
    assert secret.startswith(head) and secret.endswith(tail), (listed[0]['prefix'], secret)

    # The team key drives the agent tools over MCP.
    tools = [tool['name'] for tool in mcp(secret, 'tools/list', None)['result']['tools']]
    for tool in ('search', 'folders', 'list_documents', 'ingest_status', 'write_document', 'ingest_link', 'delete_document'):
        assert tool in tools, (tool, tools)
    written = mcp(secret, 'write_document', {'path': 'projects/agent-a/note.md', 'content': '# 笔记\n\nacceptance 内容\n'})
    assert written['result']['isError'] is False, written
    job = written['result']['structuredContent']['job_id']
    status = mcp(secret, 'ingest_status', {'job_id': job})['result']['structuredContent']
    assert status['status'] == 'ready', status
    documents = mcp(secret, 'list_documents', {})['result']['structuredContent']['documents']
    assert any(item['path'] == 'projects/agent-a/note.md' for item in documents), documents

    # The same writes work over the HTTP ingestion route.
    response, payload = request('/v1/files?path=projects/http.md', raw_body='# HTTP\n\nacceptance http\n', token=secret, method='PUT')
    assert json.loads(payload)['status'] == 'ready', payload
    listed = request('/v1/documents', token=secret)[1]
    assert b'projects/http.md' in listed, listed

    # A read only key may read but not write.
    reader = admin(f'/admin/api/teams/{team_id}/keys', {
        'name': 'reader', 'permissions': {'read': True, 'write': False, 'delete': False}}, admin_token=token)['key']
    request('/v1/files?path=nope.md', raw_body='x', token=reader, expected=403, method='PUT')
    request('/v1/search', {'query': 'acceptance', 'mode': 'fast'}, token=reader, expected=200)

    # Disabling a key stops it immediately and enabling it restores access.
    key_id = created['id']
    admin(f'/admin/api/teams/{team_id}/keys/{key_id}', {'status': 'disabled'}, admin_token=token, method='PATCH')
    request('/v1/status', token=secret, expected=401)
    admin(f'/admin/api/teams/{team_id}/keys/{key_id}', {'status': 'active'}, admin_token=token, method='PATCH')
    request('/v1/status', token=secret, expected=200)

    # Revoking a key is permanent.
    admin(f'/admin/api/teams/{team_id}/keys/{key_id}', admin_token=token, method='DELETE')
    request('/v1/status', token=secret, expected=401)

    # Archiving a team closes its keys.
    admin(f'/admin/api/teams/{team_id}', {'archived': True}, admin_token=token, method='PATCH')
    request('/v1/status', token=reader, expected=401)

    # The audit trail records the management and the agent actions.
    entries = admin('/admin/api/audit?limit=100', admin_token=token)['entries']
    actions = {entry['action'] for entry in entries}
    for action in ('team.create', 'key.create', 'key.status', 'ingest.write'):
        assert action in actions, (action, actions)
    assert any(entry['actor'] == 'agent' for entry in entries), 'agent actions must be attributed'

    # Repeated wrong passwords are throttled.
    outcomes = []
    for _ in range(12):
        try:
            admin('/admin/session', {'password': 'still wrong'}, expected=429)
            outcomes.append(429)
            break
        except AssertionError:
            outcomes.append(401)
    assert outcomes[-1] == 429, outcomes
    assert outcomes.count(401) >= 3, outcomes

    print('Team administration console acceptance passed')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--binary', required=True)
    arguments = parser.parse_args()
    binary = str(Path(arguments.binary).resolve())
    with tempfile.TemporaryDirectory(prefix='sag-team-admin-e2e-') as temporary:
        data = Path(temporary).resolve() / 'data'
        data.mkdir()
        run(binary, data)


if __name__ == '__main__':
    main()
