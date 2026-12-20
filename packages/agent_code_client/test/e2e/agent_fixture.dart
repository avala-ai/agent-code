import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:agent_code_client/models/agent_instance.dart';
import 'package:test/test.dart';

/// Start the CLI in isolation. Neither the developer's agent installation nor
/// their configuration, provider selection or permission grants enter the test.
Future<AgentInstance> startTestAgent({required bool allowDate}) async {
  final env = Platform.environment;
  final binary = env['AGENT_BINARY_PATH'];
  if (binary == null || !File(binary).existsSync()) {
    throw StateError('Set AGENT_BINARY_PATH to the compiled agent');
  }

  // A local test double must bring its own synthetic credential. Never send
  // the hosted provider secret to an override URL.
  final endpoint =
      env['AGENT_CODE_API_BASE_URL'] ?? 'https://openrouter.ai/api/v1';
  final live = endpoint == 'https://openrouter.ai/api/v1';
  if (!live && !RegExp(r'^http://127\.0\.0\.1:\d+/v1$').hasMatch(endpoint)) {
    throw StateError('Expected the hosted provider or a loopback fixture');
  }
  final credential = env[live ? 'OPENROUTER_API_KEY' : 'AGENT_E2E_FIXTURE_KEY'];
  if (credential == null || credential.isEmpty) {
    throw StateError('Missing test provider credential');
  }

  final temp = await Directory.systemTemp.createTemp('agent_e2e_');
  addTearDown(() => temp.delete(recursive: true));
  final home = await temp.resolveSymbolicLinks();
  await _checkAncestors(Directory(home));
  await Directory('$home/.agent').create();
  // Config::load searches ancestors independently for each of these files.
  await File('$home/.agent/settings.toml').writeAsString(_settings(allowDate));
  await File('$home/.agent/settings.local.toml').create();
  final process = await Process.start(
    File(binary).absolute.path,
    ['--serve', '--port', '0', '-C', home, '--permission-mode', 'deny'],
    workingDirectory: home,
    includeParentEnvironment: false,
    environment: {
      'HOME': home,
      'XDG_CONFIG_HOME': '$home/.config',
      'XDG_CACHE_HOME': '$home/.cache',
      'XDG_DATA_HOME': '$home/.local/share',
      'TMPDIR': home,
      'GIT_CEILING_DIRECTORIES': Directory(home).parent.path,
      'TOKIO_WORKER_THREADS': '2',
      'PATH': '/usr/bin:/bin',
      'LC_ALL': 'C',
      'TZ': 'UTC',
      'OPENROUTER_API_KEY': credential,
      'AGENT_CODE_API_BASE_URL': endpoint,
      'AGENT_CODE_MODEL':
          env['AGENT_CODE_MODEL'] ?? 'deepseek/deepseek-v4-flash',
    },
  );
  addTearDown(() async {
    process.kill(ProcessSignal.sigint);
    try {
      await process.exitCode.timeout(const Duration(seconds: 3));
    } on TimeoutException {
      process.kill(ProcessSignal.sigkill);
      await process.exitCode.timeout(const Duration(seconds: 3));
    }
  });
  return _startup(process, home);
}

// memory::hierarchical_project_files walks to the nearest .git marker itself,
// independently of Git's ceiling. Without one it reads only the new directory.
// Reject both normal checkouts and worktree files on the resolved TMPDIR path.
Future<void> _checkAncestors(Directory dir) async {
  while (true) {
    final marker =
        await FileSystemEntity.type('${dir.path}/.git', followLinks: false);
    if (marker != FileSystemEntityType.notFound) {
      throw StateError(
          'Set TMPDIR outside any Git checkout for agent E2E tests');
    }
    final parent = dir.parent;
    if (parent.path == dir.path) return;
    dir = parent;
  }
}

// Default deny covers mutations. Tool::check_permissions requires explicit
// denies for read-only tools, including those executed during streaming.
// The pre_tool_use hook also vetoes compound commands and extra Bash options.
String _settings(bool allowDate) {
  const readTools = [
    'FileRead',
    'Glob',
    'Grep',
    'LSP',
    'ListMcpResources',
    'ReadMcpResource',
    'TaskGet',
    'TaskList',
    'TaskOutput',
    'TaskCreate',
    'TaskUpdate',
    'TodoWrite',
    'AskUserQuestion',
    'EnterPlanMode',
    'ExitPlanMode',
    'ToolSearch',
    'CronList',
    'Monitor',
    'Sleep',
    'Skill',
    'WebSearch',
    'WebFetch',
  ];
  final denied = allowDate ? readTools : ['*'];
  final rules = [
    for (final tool in denied) '{ tool = "$tool", action = "deny" }',
    if (allowDate) '{ tool = "Bash", pattern = "date", action = "allow" }',
  ];
  // Config get and list_supported allow reads regardless of the '*' rule.
  // The pre-tool hook must veto even tools hidden from the provider schema.
  const dateOnly =
      r"""[[ "$AGENT_CODE_HOOK_TOOL" == Bash && "$AGENT_CODE_HOOK_CONTEXT" == '{"command":"date"}' ]]""";
  return '''
[security]
disable_bypass_permissions = true
disable_skill_shell_execution = true

[features]
extract_memories = false

[permissions]
default_mode = "deny"
${allowDate ? 'allowed_tools = ["Bash"]' : 'disallowed_tools = ["*"]'}
rules = [
  ${rules.join(',\n  ')}
]

[[hooks]]
event = "pre_tool_use"
[hooks.action]
type = "shell"
command = ${jsonEncode(allowDate ? dateOnly : 'exit 1')}
''';
}

// crates/cli/src/serve.rs::run_server announces the bound loopback address
// and WebSocket token on private stderr. The lockfile only carries metadata.
Future<AgentInstance> _startup(Process process, String cwd) {
  const address = 'agent-code server listening on http://127.0.0.1:';
  const auth = 'Auth token: ';
  final ready = Completer<AgentInstance>();
  int? port;
  void failStartup(Object _) {
    if (!ready.isCompleted) {
      ready.completeError(StateError('Agent startup failed'));
    }
  }

  // Drain both pipes for the entire run. Never log the child's private output.
  process.stdout.listen(null, onError: failStartup);
  process.stderr
      .transform(const Utf8Decoder(allowMalformed: true))
      .transform(const LineSplitter())
      .listen((line) {
    if (ready.isCompleted) return;
    if (line.startsWith(address)) {
      port = int.tryParse(line.substring(address.length));
    } else if (line.startsWith(auth)) {
      final bound = port;
      final token = line.substring(auth.length).trim();
      if (bound == null || bound < 1 || bound > 65535 || token.isEmpty) {
        failStartup(line);
        return;
      }
      ready.complete(AgentInstance(
        pid: process.pid,
        port: bound,
        cwd: cwd,
        token: token,
      ));
    }
  }, onError: failStartup);
  process.exitCode.then((code) {
    if (!ready.isCompleted) {
      ready.completeError(
          StateError('Agent exited during startup with code $code'));
    }
  });
  return ready.future.timeout(const Duration(seconds: 10),
      onTimeout: () =>
          throw StateError('Agent did not announce its port and token'));
}
