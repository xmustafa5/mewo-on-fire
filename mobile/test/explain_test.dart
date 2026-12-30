import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_foreground_task/flutter_foreground_task.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:mewo_on_fire/app_state.dart';
import 'package:mewo_on_fire/models.dart';
import 'package:mewo_on_fire/ui/answer_screen.dart';
import 'package:mewo_on_fire/ui/chat_screen.dart';
import 'package:mewo_on_fire/ui/theme/ember.dart';
import 'package:shared_preferences/shared_preferences.dart';

const String asks = '5e550000-0000-4000-8000-000000000001';
const String explains = '5e550000-0000-4000-8000-000000000002';
const String label = 'Explain in a new session';

/// What the app sent to its background service for a new session.
final List<Map<String, dynamic>> asked = <Map<String, dynamic>>[];

/// What the PC answers to it.
Map<String, dynamic> answer = <String, dynamic>{};

void tell(Map<String, dynamic> msg) {
  // ignore: invalid_use_of_visible_for_testing_member
  for (final f in FlutterForegroundTask.dataCallbacks.toList()) {
    f(jsonEncode(msg));
  }
}

Map<String, dynamic> session(String id, String state) => {
      'pc_id': 'pc',
      'pc_name': 'Mac',
      'session': {'id': id, 'short': id.substring(0, 8), 'title': id == asks ? 'Import wizard' : 'Explain: Import wizard', 'state': state, 'last_text': 'Done.', 'listening': true},
    };

void setSessions(String state) => tell({
      'type': 'sessions',
      'sessions': [session(asks, state), session(explains, 'working')],
    });

void setQuestion(bool waits) => tell({
      'type': 'requests',
      'requests': [
        if (waits)
          {
            'pc_id': 'pc',
            'pc_name': 'Mac',
            'request': {
              'id': 'aabbccdd',
              'ts': 1,
              'kind': 'question',
              'project': 'shop',
              'session': asks.substring(0, 8),
              'title': 'Question',
              'questions': [
                {
                  'question': 'Which one?',
                  'options': [
                    {'label': 'A', 'description': 'the first'},
                    {'label': 'B'},
                  ],
                },
              ],
            },
          },
      ],
    });

void main() {
  setUp(() async {
    TestWidgetsFlutterBinding.ensureInitialized();
    SharedPreferences.setMockInitialValues(<String, Object>{});
    asked.clear();
    answer = {'ok': true, 'session_id': explains};
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(const MethodChannel('flutter_foreground_task/methods'), (call) async {
      if (call.method == 'isRunningService') return true;
      if (call.method != 'sendData') return null;
      final m = jsonDecode(call.arguments as String) as Map<String, dynamic>;
      if (m['cmd'] == 'refresh_sessions') setSessions('idle');
      if (m['cmd'] == 'get_chat') {
        tell({
          'type': 'chat',
          'pc_id': 'pc',
          'session_id': m['session_id'],
          'title': '',
          'items': [
            {'id': 'u', 'ts': 1, 'role': 'user', 'text': 'Build it'},
            {'id': 'a', 'ts': 2, 'role': 'assistant', 'text': m['session_id'] == asks ? 'It is built.' : 'Here is what it means.'},
          ],
        });
      }
      final frame = m['frame'];
      if (m['cmd'] == 'policy' && frame is Map && frame['type'] == 'explain') {
        asked.add(Map<String, dynamic>.from(frame));
        tell({'type': 'explain_result', 'pc_id': 'pc', 'client_id': frame['client_id'], ...answer});
      }
      return null;
    });
    await AppState.instance.init();
  });

  /// Animations that never end (the flame) rule out pumpAndSettle.
  Future<void> settle(WidgetTester t) async {
    for (var i = 0; i < 12; i++) {
      await t.pump(const Duration(milliseconds: 150));
    }
  }

  Future<void> open(WidgetTester t, Route<void> Function() route, {required String state, required bool question}) async {
    t.view.physicalSize = const Size(1170, 2532);
    t.view.devicePixelRatio = 3;
    final nav = GlobalKey<NavigatorState>();
    await t.pumpWidget(MaterialApp(theme: emberTheme(), navigatorKey: nav, home: const Scaffold(body: Text('home'))));
    setSessions(state);
    setQuestion(question);
    nav.currentState!.push(route());
    await settle(t);
  }

  /// Leaves no timer behind.
  Future<void> close(WidgetTester t) async {
    await t.pumpWidget(const SizedBox());
    await t.pump(const Duration(minutes: 5));
  }

  ChatScreen top(WidgetTester t) => t.widget<ChatScreen>(find.byType(ChatScreen).last);

  testWidgets('under the last reply: asks the PC and opens the new chat', (t) async {
    await open(t, () => ChatScreen.route('pc', asks), state: SessionState.idle, question: false);
    expect(find.text(label), findsOneWidget);
    await t.tap(find.text(label));
    await settle(t);
    expect(asked.single, containsPair('session_id', asks));
    expect(asked.single, containsPair('text', 'It is built.'));
    expect(top(t).sessionId, explains);
    expect(find.text('Here is what it means.'), findsOneWidget);
    await close(t);
  });

  testWidgets('not while it works', (t) async {
    await open(t, () => ChatScreen.route('pc', asks), state: SessionState.working, question: false);
    expect(find.text(label), findsNothing);
    await close(t);
  });

  testWidgets('on the card of a question: with its options, and once', (t) async {
    await open(t, () => ChatScreen.route('pc', asks), state: SessionState.waiting, question: true);
    expect(find.text(label), findsOneWidget);
    await t.tap(find.text(label));
    await settle(t);
    expect(asked.single['text'], 'Which one?\n(Choose one)\n1. A: the first\n2. B');
    expect(top(t).sessionId, explains);
    expect(AppState.instance.requests, hasLength(1)); // not answered
    await close(t);
  });

  testWidgets('from a held message', (t) async {
    await open(t, () => ChatScreen.route('pc', asks), state: SessionState.working, question: false);
    await t.longPress(find.text('It is built.'));
    await settle(t);
    await t.tap(find.text(label));
    await settle(t);
    expect(asked.single['text'], 'It is built.');
    expect(top(t).sessionId, explains);
    await close(t);
  });

  testWidgets('on the answer screen: answered elsewhere, the explanation stays', (t) async {
    await open(t, () => AnswerScreen.route('pc', 'aabbccdd'), state: SessionState.waiting, question: true);
    await t.tap(find.text(label));
    await settle(t);
    expect(top(t).sessionId, explains);
    tell({'type': 'resolved', 'pc_id': 'pc', 'request_id': 'aabbccdd', 'by': 'pc'});
    await settle(t);
    expect(find.text('Here is what it means.'), findsOneWidget);
    expect(find.byType(AnswerScreen, skipOffstage: false), findsNothing);
    await close(t);
  });

  testWidgets('says why not, and stays', (t) async {
    answer = {'ok': false, 'error': 'It is opening already'};
    await open(t, () => ChatScreen.route('pc', asks), state: SessionState.idle, question: false);
    await t.tap(find.text(label));
    await settle(t);
    expect(find.text('It is opening already'), findsOneWidget);
    expect(top(t).sessionId, asks);
    await close(t);
  });
}
