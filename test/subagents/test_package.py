import asyncio
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from paths import ROOT, TEST_ROOT, REPO_ROOT, WORKER_ROOT
from metis_subagent.common import BASE_ENV_KEYS, AgentError, live_identity, crop

WINDOWS_BASE_ENV = tuple(k for k in BASE_ENV_KEYS if k.upper() in {
    'SYSTEMROOT','WINDIR','COMSPEC','PATHEXT','USERPROFILE','HOMEDRIVE','HOMEPATH',
    'APPDATA','LOCALAPPDATA','TEMP','TMP'})
from metis_subagent.client import call_timeout, boot_budget
from unittest.mock import patch

class ClientTimeoutBudget(unittest.TestCase):
    """A slow-but-healthy boot must not be reported as a failed mutation: the
    client wait has to cover the daemon's own boot budget."""
    def test_boot_ops_cover_daemon_boot_budget(self):
        budget=boot_budget(None)                       # startup_timeout_seconds default 30
        self.assertGreaterEqual(call_timeout('spawn',{},None),budget)
        self.assertGreaterEqual(call_timeout('respawn',{},None),budget)
        self.assertGreaterEqual(call_timeout('close',{},None),budget)
        for op in ('soft_interrupt','message','followup'):
            self.assertGreaterEqual(call_timeout(op,{},None),budget)
        self.assertGreater(budget,45)
    def test_autostart_keeps_its_budget_after_process_creation(self):
        from metis_subagent import client
        peer = (object(), object())
        for returncode in (None, 0):  # A competing starter can exit normally while another daemon takes the lease.
            with self.subTest(returncode=returncode), tempfile.TemporaryDirectory() as tmp:
                elapsed = 0
                async def pause(_delay):
                    nonlocal elapsed
                    elapsed += 3
                async def connect(_home):
                    if elapsed < 12:  # Ready after the old 8s cutoff, but inside the shared 38s budget.
                        raise FileNotFoundError()
                    return peer
                async def run():
                    process = SimpleNamespace(poll=lambda: returncode)
                    with (patch.object(client, 'time', SimpleNamespace(monotonic=lambda: elapsed)),
                          patch.object(client, 'asyncio', SimpleNamespace(sleep=pause)),
                          patch.object(client.ipc, 'connect', connect),
                          patch.object(client, 'boot_budget', return_value=38),
                          patch.object(client.subprocess, 'Popen', return_value=process)):
                        self.assertEqual(await client.connect_daemon(Path(tmp), True), peer)
                asyncio.run(run())

    def test_boot_timeout_ignores_model_inactivity_limit(self):
        self.assertEqual(call_timeout('spawn',{'idle_timeout_seconds':604800},None),
                         call_timeout('spawn',{},None))

    def test_spawn_exposes_inactivity_not_total_timeout(self):
        from metis_subagent.schema import validate_op
        from metis_subagent.config import load_config
        validate_op('spawn',{'scope':'scope','request_id':'new','task':'long work','idle_timeout_seconds':60})
        with self.assertRaises(AgentError):
            validate_op('spawn',{'scope':'scope','request_id':'old','task':'long work','timeout_seconds':60})
        with tempfile.TemporaryDirectory() as path:
            home=Path(path)
            native=home/'metis-pi.toml'
            native.write_text('[subagents]\ndefaultIdleTimeoutSeconds=900\n')
            with patch.dict(os.environ, {'METIS_PI_CONFIG':str(native)}):
                config=load_config(home)
            self.assertEqual(config['default_idle_timeout_seconds'],900)
    def test_wait_scales_with_its_own_timeout(self):
        from metis_subagent.common import DEFAULT_WAIT_SECONDS, MAX_WAIT_SECONDS
        self.assertEqual(call_timeout('wait',{},None),DEFAULT_WAIT_SECONDS+10)
        self.assertEqual(call_timeout('wait',{'timeout_seconds':MAX_WAIT_SECONDS},None),MAX_WAIT_SECONDS+10)
        self.assertGreater(call_timeout('wait',{'timeout_seconds':120},None),
                           call_timeout('wait',{'timeout_seconds':25},None))
        self.assertEqual(call_timeout('list',{},None),45)


    def test_wait_schema_exposes_seconds_only(self):
        from metis_subagent.schema import NATIVE_BY_NAME, validate_op
        from metis_subagent.common import AgentError
        props=NATIVE_BY_NAME['subagents_wait_agent']['inputSchema']['properties']
        self.assertNotIn('timeout_ms',props)
        self.assertEqual(props['mode'],{'type':'string','enum':['any','all'],'default':'any'})
        self.assertEqual((props['timeout_seconds']['default'],props['timeout_seconds']['maximum']),(600,3600))
        for seconds in (0,1,600,3600):
            validate_op('wait',{'scope':'scope','timeout_seconds':seconds})
        for args in ({'timeout_ms':600000},{'timeout_seconds':3601},{'timeout_seconds':-1},{'timeout_seconds':True}):
            with self.subTest(args=args),self.assertRaises(AgentError): validate_op('wait',{'scope':'scope',**args})
        validate_op('wait',{'scope':'scope','mode':'all','timeout_seconds':0})

class RuntimeRevision(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='subagent-revision-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        backend = self.root / 'src/subagents/backend'
        package = backend / 'metis_subagent'
        package.mkdir(parents=True)
        self.worker = self.root / 'src/subagents/worker'
        self.worker.mkdir()
        for name in ('__init__.py', 'paths.py'):
            (package / name).write_bytes((ROOT / 'metis_subagent' / name).read_bytes())
        (backend / 'main.py').write_text('# fixture entrypoint\n')
        (self.root / 'package.json').write_text('{"version":"fixture"}')
        (self.root / 'src/extension-paths.ts').write_text('// fixture\n')
        (self.root / 'src/presentation').mkdir()
        (self.root / 'src/presentation/tool-source.mjs').write_text('// fixture\n')
        self.template = self.root / 'metis-pi.toml'
        self.template.write_text('[subagents]\nrpcTimeoutSeconds=20\n')
        self.backend = backend

    def revision(self):
        script = (
            'import sys;sys.path.insert(0,sys.argv[1]);'
            'from metis_subagent import RUNTIME_REVISION;print(RUNTIME_REVISION)'
        )
        return subprocess.check_output(
            [sys.executable, '-I', '-B', '-c', script, str(self.backend)], text=True, timeout=5
        ).strip()

    def test_unrelated_config_comments_and_order_do_not_change_runtime_identity(self):
        original = self.revision()
        self.template.write_text(
            '# semantic defaults changed\n[neuralSearch.semantic]\ncacheBudgetMiB=512\n'
            '[subagents] # same effective defaults\nrpcTimeoutSeconds = 20\n'
        )
        self.assertEqual(self.revision(), original)

    def test_subagent_defaults_and_worker_code_still_change_runtime_identity(self):
        original = self.revision()
        self.template.write_text('[subagents]\nrpcTimeoutSeconds=21\n')
        changed = self.revision()
        self.assertNotEqual(changed, original)
        (self.worker / 'fixture.mjs').write_text('// worker implementation changed\n')
        self.assertNotEqual(self.revision(), changed)


class ProcessIdentity(unittest.TestCase):
    def test_pid_reuse_is_not_live_owner(self):
        # Verdict logic shared by both platforms: patch the identity source that
        # live_identity() actually consults.
        source = ('metis_subagent.windows.process_identity' if sys.platform == 'win32'
                  else 'metis_subagent.common.process_identity')
        with patch(source,return_value='boot:new-tick'):
            self.assertFalse(live_identity(123,'boot:old-tick'))
            self.assertTrue(live_identity(123,'boot:new-tick'))
        with patch(source,return_value='unknown'):
            self.assertIsNone(live_identity(123,'boot:old-tick'))
    def test_utf8_crop(self):
        self.assertEqual(crop('🙂字',4),'🙂')
        self.assertEqual(crop('🙂字',3),'')

class ProfileDefaultsOrder(unittest.TestCase):
    def test_table_order_keeps_custom_profile_launch_settings(self):
        from metis_subagent.config import load_config, launch_spec
        with tempfile.TemporaryDirectory(prefix='profile-order-') as tmp:
            root = Path(tmp)
            default = '[subagents.profiles.default]\ntools=["read"]\nmodel="mock"\nprovider="offline"\n'
            custom = '[subagents.profiles.review]\nskills=[]\n'
            host = {'kind':'pi','sdk_path':str(root/'index.js'),'node_path':sys.executable,
                    'model':{'provider':'parent','id':'parent-model'}}
            observations = []
            for text in (custom + default, default + custom):
                path = root/'metis-pi.toml'
                path.write_text(text)
                with patch.dict(os.environ, {'METIS_PI_CONFIG':str(path)}):
                    config = load_config(root)
                spec = launch_spec(config,'review',None,tmp,'write',host=host)
                observations.append((spec['builtins'],spec['model'],spec['argv'][spec['argv'].index('--provider')+1]))
                self.assertEqual(config['profiles']['reader']['tools'],['read','grep','find','ls'])
            self.assertEqual(observations,[(['read'],'mock','offline')]*2)

class SdkTransport(unittest.TestCase):
    def test_managed_explicit_allowlist_bounds_mcp_registration(self):
        # Real SDK + stock MCP extension + local stdio fixture. No prompt/model
        # request; the public /mcp command waits for connection before snapshot.
        sdk=(REPO_ROOT/'node_modules/@earendil-works/pi-coding-agent/dist/index.js').resolve()
        server_tools={'mcp__compat__echo','mcp__compat__delete_file','mcp__compat__status','mcp__compat__unannounced'}
        resources={'list_mcp_resources','list_mcp_resource_templates','read_mcp_resource'}
        mcp=server_tools | resources
        cases=[
            ([],mcp,True),
            (['--no-builtin-tools'],mcp,True),
            (['--tools','codemode,read'],set(),True),
            (['--tools','codemode,read','--exclude-tools','read'],set(),False),
            (['--tools','codemode,read,list_mcp_resources'],{'list_mcp_resources'},True),
            (['--tools','codemode,read,list_mcp_resources','--exclude-tools','list_mcp_resources'],set(),True),
            (['--tools','codemode,read,mcp__compat__echo'],{'mcp__compat__echo'},True),
            (['--tools','codemode,read,mcp__compat__echo','--exclude-tools','mcp__compat__echo'],set(),True),
            (['--tools',''],set(),False),
            (['--no-tools'],set(),False),
        ]
        for flags,expected,read_allowed in cases+[
                (['--tools',pattern],None,None) for pattern in ('*','*echo','read*')]:
            with self.subTest(flags=flags),tempfile.TemporaryDirectory(prefix='managed-mcp-') as tmp:
                root=Path(tmp)
                extension=root/'probe.mjs'
                events=root/'events.jsonl'
                (root/'settings.json').write_text(json.dumps({'defaultTools':['codemode','read']}))
                extension.write_text(
                    f'import {{ createMcpExtension }} from {json.dumps(sdk.as_uri())};\n'
                    'export default pi => {\n'
                    '  createMcpExtension()(pi);\n'
                    '  pi.registerMcpServer("compat",'+json.dumps({'command':sys.executable,
                        'args':[str(TEST_ROOT/'fake_mcp_stdio.py')],
                        'env':{'FAKE_MCP_EVENTS':str(events),'FAKE_MCP_RESOURCES':'1'}})+');\n'
                    '  pi.registerCommand("policy-snapshot", {handler() {\n'
                    '    process.stderr.write("POLICY_SNAPSHOT "+JSON.stringify({\n'
                    '      all:pi.getAllTools().map(t=>t.name),active:pi.getActiveTools()})+"\\n");\n'
                    '  }});\n'
                    '  pi.on("session_start", () => {\n'
                    '    pi.sendUserMessage("/mcp", {expandPromptTemplates:true});\n'
                    '    pi.sendUserMessage("/policy-snapshot", {expandPromptTemplates:true});\n'
                    '  });\n'
                    '};\n')
                # The plain-SDK baseline needs the same non-secret OS locations a
                # managed child gets, or Node cannot start on Windows.
                env={**{k: os.environ[k] for k in WINDOWS_BASE_ENV if k in os.environ},
                     'PATH':os.environ['PATH'],'HOME':tmp,'TMPDIR':tmp,'PI_CODING_AGENT_DIR':tmp,
                     'XDG_CACHE_HOME':tmp,'XDG_CONFIG_HOME':tmp,'XDG_DATA_HOME':tmp,
                     'PI_AGENTS_HOST':'pi','PI_OFFLINE':'1','PI_SKIP_VERSION_CHECK':'1'}
                cmd=['node',str(WORKER_ROOT/'pi-sdk.mjs'),str(sdk),'--offline',
                     '--no-skills','--no-context-files','--no-themes','--no-prompt-templates',
                     '--extension',str(TEST_ROOT/'pi_mock_provider.ts'),'--extension',str(extension),
                     '--provider','pi-mock-offline','--model','mock',*flags]
                proc=subprocess.Popen(cmd,cwd=tmp,env=env,text=True,
                    stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
                try:
                    stdout,stderr=proc.communicate('{"id":"ready","type":"get_state"}\n',timeout=20)
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.communicate(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.communicate()
                self.assertNotIn('PI_MOCK_REPLY',stderr,'boot must not send a model request')
                if expected is None:
                    self.assertNotEqual(proc.returncode,0)
                    self.assertIn('Unsupported managed tool allowlist pattern:',stderr)
                    self.assertIn('exact ordinary tool names and explicit mcp__ names or globs',stderr)
                    self.assertNotIn('POLICY_SNAPSHOT',stderr)
                    self.assertFalse(events.exists(),'invalid policy must fail before connecting MCP')
                    continue
                self.assertEqual(proc.returncode,0,stderr)
                ready=next(e for e in map(json.loads,stdout.splitlines()) if e.get('id')=='ready')
                self.assertTrue(ready['success'],ready)
                self.assertFalse(ready['data'].get('configurationError'),ready)
                self.assertEqual(ready['data']['toolRenderers'].get('read'),'builtin' if read_allowed else None)
                if read_allowed: self.assertEqual(ready['data']['toolRenderers'].get('codemode'),'builtin')
                snapshot=json.loads(next(line.removeprefix('POLICY_SNAPSHOT ')
                    for line in stderr.splitlines() if line.startswith('POLICY_SNAPSHOT ')))
                self.assertEqual(set(snapshot['all']) & mcp,expected)
                self.assertEqual('read' in snapshot['all'],read_allowed)
                self.assertEqual('read' in snapshot['active'],read_allowed and '--no-builtin-tools' not in flags)
                if read_allowed: self.assertIn('codemode',snapshot['active'])
                stages=[json.loads(line)['event'] for line in events.read_text().splitlines()]
                self.assertIn('tools-list-received',stages,'deny must not be inferred from a failed connection')
                self.assertNotIn('resources-list-received',stages)
                self.assertNotIn('call-received',stages)
                self.assertNotIn('resource-read-received',stages)

    def test_managed_guard_ignores_only_pi_resume_metadata(self):
        # Display-only resume metadata must not admit unsupported CLI options or future parsed fields.
        sdk=(REPO_ROOT/'node_modules/@earendil-works/pi-coding-agent/dist/index.js').resolve()
        base=['--offline','--no-skills','--no-context-files','--no-themes','--no-prompt-templates']
        with tempfile.TemporaryDirectory(prefix='managed-guard-') as tmp:
            root=Path(tmp)
            env={**{k: os.environ[k] for k in WINDOWS_BASE_ENV if k in os.environ},
                 'PATH':os.environ['PATH'],'HOME':tmp,'TMPDIR':tmp,'PI_CODING_AGENT_DIR':tmp,
                 'XDG_CACHE_HOME':tmp,'XDG_CONFIG_HOME':tmp,'XDG_DATA_HOME':tmp,
                 'PI_AGENTS_HOST':'pi','PI_OFFLINE':'1','PI_SKIP_VERSION_CHECK':'1'}
            def boot(sdk_path, flags):
                proc=subprocess.run(['node',str(WORKER_ROOT/'pi-sdk.mjs'),str(sdk_path),*base,*flags],
                    cwd=tmp,env=env,text=True,capture_output=True,timeout=60,
                    input='{"id":"ready","type":"get_state"}\n')
                return proc.returncode,proc.stdout,proc.stderr
            for flags,key in ((['--resume'],'resume'),(['--no-mcp'],'noMcp'),
                              (['--approve'],'projectTrustOverride')):
                with self.subTest(flags=flags):
                    code,stdout,stderr=boot(sdk,flags)
                    self.assertNotEqual(code,0,stderr)
                    self.assertIn(f'Unsupported managed Pi option: {key}',stderr)
                    self.assertNotIn('"ready"',stdout)
            fake=root/'fake-sdk.mjs'
            fake.write_text('export const parseArgs=()=>({mode:"rpc",messages:[],fileArgs:[],'
                            'unknownFlags:new Map(),resumeFlags:[],diagnostics:[],futureField:1});\n')
            code,stdout,stderr=boot(fake,[])
            self.assertNotEqual(code,0,stderr)
            self.assertIn('Unsupported managed Pi option: futureField',stderr)
            self.assertNotIn('"ready"',stdout)

    def test_native_sdk_command_resolves_only_to_plugin_files(self):
        from metis_subagent.worker import managed_command
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); (root/'dist/bundle').mkdir(parents=True)
            node=str(root/'node'); Path(node).touch(); Path(node).chmod(0o755)
            manifest=root/'package.json'; manifest.write_text('{"name":"@earendil-works/pi-coding-agent","version":"1.11.0"}')
            cli=root/'dist/bundle/cli.js'; cli.write_text('unchanged cli'); cli.chmod(0o755)
            sdk=root/'dist/index.js'; sdk.write_text('unchanged sdk')
            before={p:p.read_bytes() for p in (manifest,cli,sdk)}
            argv=managed_command([node,str(cli),'--mode','rpc'],sdk_path=str(sdk))
            self.assertEqual(argv,[node,str(WORKER_ROOT/'pi-sdk.mjs'),str(sdk),'--mode','rpc'])
            self.assertEqual({p:p.read_bytes() for p in before},before)

    def test_native_sdk_command_admits_only_the_supported_stable_release(self):
        from metis_subagent.worker import managed_command
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); (root/'dist/bundle').mkdir(parents=True)
            manifest=root/'package.json'
            cli=root/'dist/bundle/cli.js'; cli.write_text('unchanged cli')
            cli.chmod(0o755)
            sdk=root/'dist/index.js'; sdk.write_text('unchanged sdk')
            argv=[sys.executable,str(cli),'--mode','rpc']
            for version in ('1.11.0','1.11.0+build.5','1.11.0+sha.abcdef'):
                manifest.write_text(json.dumps({'name':'@earendil-works/pi-coding-agent','version':version}))
                with self.subTest(version=version):
                    self.assertEqual(managed_command(argv,sdk_path=str(sdk)),
                                     [argv[0],str(WORKER_ROOT/'pi-sdk.mjs'),str(sdk),'--mode','rpc'])
            # Older releases, prereleases and future/implicit releases are refused: no
            # compatibility matrix and no implicit permission for unknown ones.
            for version in (
                None, False, 152, [], {}, '', 'unknown', '0.85.1', '1.3.0', '1.4.0', '1.5.0', '1.5.1', '1.5.2',
                '1.6.0', '1.6.1', '1.7.0', '1.7.0+build.5', '1.8.0', '1.8.0+build.5', '1.9.0', '1.9.0+build.5',
                '1.9.1', '1.10.0', '1.11.0-rc.1', '1.11.1', '2.0.0',
                '01.11.0', '1.010.0', '1.11.00', '1.11.0+build..5', '1.11.0+.', '1.11.0+build_5',
            ):
                manifest.write_text(json.dumps({'name':'@earendil-works/pi-coding-agent','version':version}))
                with self.subTest(version=version):
                    with self.assertRaises(AgentError) as error:
                        managed_command(argv,sdk_path=str(sdk))
                    self.assertEqual(error.exception.code,'unsupported_pi_version')
            # A different package that happens to carry 1.11.0 is still not the Pi SDK.
            manifest.write_text(json.dumps({'name':'@example/not-pi','version':'1.11.0'}))
            with self.assertRaises(AgentError) as foreign:
                managed_command(argv,sdk_path=str(sdk))
            self.assertEqual(foreign.exception.code,'unsupported_pi_version')

    def test_native_sdk_command_admits_the_installed_host_release(self):
        from metis_subagent.worker import managed_command
        sdk=REPO_ROOT/'node_modules/@earendil-works/pi-coding-agent/dist/index.js'
        self.assertTrue(sdk.is_file(),f'install the host dependencies first: {sdk}')
        argv=[sys.executable,str(sdk),'--mode','rpc']
        self.assertEqual(managed_command(argv,sdk_path=str(sdk)),
                         [argv[0],str(WORKER_ROOT/'pi-sdk.mjs'),str(sdk),'--mode','rpc'])
