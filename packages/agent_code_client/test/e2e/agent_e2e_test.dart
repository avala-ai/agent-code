@Tags(['e2e'])
import 'dart:async';
import 'dart:io';

import 'package:agent_code_client/models/json_rpc.dart';
import 'package:agent_code_client/services/ws_client.dart';
import 'package:http/http.dart' as http;
import 'package:test/test.dart';

import 'agent_fixture.dart';

const _shortWait = Duration(seconds: 5);

/// Run with AGENT_BINARY_PATH and OPENROUTER_API_KEY as in client-e2e.yml.
/// The shared client exercises the real CLI's authenticated WebSocket API.
void main() {
  group('Agent E2E', () {
    test('health endpoint responds', () async {
      final instance = await startTestAgent(allowDate: false);
      final client = http.Client();
      addTearDown(client.close);
      final response = await client
          .get(Uri.parse('http://127.0.0.1:${instance.port}/health'))
          .timeout(_shortWait);
      expect(response.statusCode, 200);
      expect(response.body, 'ok');
    });

    test('status returns session info', () async {
      final ws = await _connect();
      final status = await ws.getStatus().timeout(_shortWait);
      expect(status.sessionId, isNotEmpty);
      expect(status.version, isNotEmpty);
      expect(status.turnCount, 0);
      expect(status.costUsd, 0.0);
    });

    test('send message and receive streaming events', () async {
      final ws = await _connect();
      final result = await _textTurn(ws, 'Say exactly: hello world');
      expect(result['turn_count'], 1);
    });

    test('send message that triggers a tool call', () async {
      final ws = await _connect(allowDate: true);
      final start = DateTime.now().toUtc();
      final (result, events) = await _turn(
        ws,
        'Use Bash exactly once with only {"command":"date"}. '
        'Report the current date from its output.',
      );
      // serve.rs::SseEvent exposes the input, success flag and real stdout.
      expect(result['tools_used'], ['Bash']);
      expect(
        events.map((event) => event.method),
        containsAllInOrder([
          'events/tool_start',
          'events/tool_result',
          'events/done',
        ]),
      );
      final call = events.singleWhere((e) => e.method == 'events/tool_start');
      expect(call.params['name'], 'Bash');
      expect(call.params['input'], {'command': 'date'});
      final output =
          events.singleWhere((e) => e.method == 'events/tool_result');
      expect(output.params['name'], 'Bash');
      expect(output.params['is_error'], isFalse);
      // LC_ALL=C and TZ=UTC produce the asctime form plus a UTC zone.
      final text = (output.params['content'] as String).trim();
      expect(text, contains(' UTC '));
      final date = HttpDate.parse(text.replaceFirst(' UTC ', ' '));
      expect(
          date.isBefore(start.subtract(const Duration(seconds: 1))), isFalse);
      expect(date.isAfter(DateTime.now().toUtc()), isFalse);
    });

    test('multiple turns maintain conversation context', () async {
      final ws = await _connect();
      await _textTurn(ws, 'Remember: the secret code is ALPHA-7.');
      final result = await _textTurn(
        ws,
        'What is the secret code I told you? Reply with just the code.',
      );
      expect(result['response'], matches(RegExp(r'\bALPHA-7\b')));
      expect(result['turn_count'], 2);
    });

    test('status updates after a turn', () async {
      final ws = await _connect();
      await _textTurn(ws, 'Say hi.');
      final status = await ws.getStatus().timeout(_shortWait);
      expect(status.turnCount, 1);
      expect(status.costUsd, greaterThan(0));
      expect(status.messageCount, greaterThan(0));
    });
  },
      skip: Platform.environment.containsKey('AGENT_BINARY_PATH')
          ? false
          : 'Set AGENT_BINARY_PATH to run the agent E2E suite',
      timeout: const Timeout(Duration(seconds: 120)));
}

Future<WsClient> _connect({bool allowDate = false}) async {
  final instance = await startTestAgent(allowDate: allowDate);
  final ws = WsClient();
  addTearDown(() => ws.dispose().timeout(_shortWait));
  await ws.connect(instance.port, instance.token).timeout(_shortWait);
  return ws;
}

// These prompts never authorize a tool, even if a hidden call is attempted
// and vetoed by the fixture's permission rules or pre-tool hook.
Future<Map<String, dynamic>> _textTurn(WsClient ws, String prompt) async {
  final (result, events) = await _turn(ws, prompt);
  final methods = events.map((event) => event.method);
  expect(methods, isNot(contains('events/tool_start')));
  expect(methods, isNot(contains('events/tool_result')));
  expect(result['tools_used'], <String>[]);
  return result;
}

// ChatBloc completes streaming on events/done. Require one matching final
// notification for every RPC, including both turns of the recall scenario.
Future<(Map<String, dynamic>, List<JsonRpcNotification>)> _turn(
  WsClient ws,
  String prompt,
) async {
  final events = <JsonRpcNotification>[];
  final done = Completer<void>();
  final sub = ws.notifications.listen((event) {
    events.add(event);
    if (event.method == 'events/done' && !done.isCompleted) done.complete();
  });
  try {
    final response =
        await ws.sendMessage(prompt).timeout(const Duration(seconds: 50));
    expect(response.error, isNull);
    final result = response.result!;
    await done.future.timeout(_shortWait);
    final methods = events.map((e) => e.method);
    expect(methods, isNot(contains('events/error')));
    expect(methods.where((m) => m == 'events/done'), hasLength(1));
    expect(methods.last, 'events/done');
    // ChatBloc renders text_delta.params.text only. serve.rs::on_text
    // concatenates those same deltas to form the final response.
    final deltas = events
        .where((event) => event.method == 'events/text_delta')
        .map((event) => event.params['text']);
    expect(deltas, everyElement(isA<String>()));
    expect(result['response'], allOf(isA<String>(), isNotEmpty));
    expect(deltas.join(), result['response']);
    expect(events.last.params['response'], result['response']);
    return (result, events);
  } finally {
    await sub.cancel();
  }
}
