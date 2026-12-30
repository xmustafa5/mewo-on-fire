import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:mewo_on_fire/app_state.dart';
import 'package:mewo_on_fire/models.dart';
import 'package:mewo_on_fire/session_filter.dart';
import 'package:mewo_on_fire/ui/sessions_tab.dart';
import 'package:mewo_on_fire/ui/theme/ember.dart';
// ignore: depend_on_referenced_packages
import 'package:shared_preferences_platform_interface/in_memory_shared_preferences_async.dart';
// ignore: depend_on_referenced_packages
import 'package:shared_preferences_platform_interface/shared_preferences_async_platform_interface.dart';

SessionEntry s(String title, String state, int ts, {String project = 'shop', String pc = 'mac', String outcome = ''}) =>
    SessionEntry(
      pcId: pc,
      pcName: pc,
      session: CcSession(id: title, title: title, state: state, lastTs: ts, project: project, outcome: outcome),
    );

final List<SessionEntry> all = [
  s('Zebra', 'idle', 60),
  s('apple', 'working', 50, project: 'Blog'),
  s('Mango', 'waiting', 40, pc: 'linux'),
  s('Broken', 'idle', 30, outcome: 'failed'),
  s('Old', 'ended', 20, project: ''),
  s('Lemon', 'waiting', 10, project: 'Blog'),
];

List<String> titles(SessionFilter f) => [for (final e in f.apply(all)) e.session.title];

void main() {
  test('sorts', () {
    expect(titles(const SessionFilter()), ['Zebra', 'apple', 'Mango', 'Broken', 'Old', 'Lemon']);
    expect(titles(const SessionFilter(sort: SessionSort.needsYou)), ['Mango', 'Lemon', 'apple', 'Broken', 'Zebra', 'Old']);
    expect(titles(const SessionFilter(sort: SessionSort.name)), ['apple', 'Broken', 'Lemon', 'Mango', 'Old', 'Zebra']);
    expect(titles(const SessionFilter(sort: SessionSort.project)), ['apple', 'Lemon', 'Zebra', 'Mango', 'Broken', 'Old']);
    expect(SessionSort.parse('gone'), SessionSort.newest);
  });

  test('filters, and counts within the project and PC', () {
    expect(titles(const SessionFilter(status: 'idle')), ['Zebra']);
    expect(titles(const SessionFilter(status: 'failed')), ['Broken']);
    expect(titles(const SessionFilter(project: '')), ['Old']);
    expect(titles(const SessionFilter(status: 'waiting', project: 'Blog')), ['Lemon']);
    expect(titles(const SessionFilter(status: 'waiting', pcId: 'linux')), ['Mango']);
    expect(const SessionFilter(status: 'waiting', project: 'Blog').counts(all), {'working': 1, 'waiting': 1});
    expect(sessionProjects(all), ['Blog', 'shop', '']);
  });

  Future<void> open(WidgetTester t) async {
    t.view.physicalSize = const Size(360, 1400);
    t.view.devicePixelRatio = 1;
    addTearDown(t.view.reset);
    AppState.instance.sessions = all;
    await t.pumpWidget(MaterialApp(theme: emberTheme(), home: const SessionsTab()));
    await t.pump(const Duration(seconds: 1));
  }

  Future<void> tap(WidgetTester t, Finder f) async {
    await t.ensureVisible(f);
    await t.pump(const Duration(milliseconds: 400));
    await t.tap(f);
    await t.pump(const Duration(milliseconds: 600));
    await t.pump(const Duration(seconds: 1));
  }

  testWidgets('the tab filters, sorts, shows all again and remembers the order', (t) async {
    SharedPreferencesAsyncPlatform.instance = InMemorySharedPreferencesAsync.empty();
    await open(t);
    expect(find.text('All 6'), findsOneWidget);
    expect(find.text('Zebra'), findsOneWidget);

    await tap(t, find.text('Needs you 2'));
    expect(find.text('Zebra'), findsNothing);
    expect(find.text('Mango'), findsOneWidget);
    expect(find.text('Lemon'), findsOneWidget);
    expect(find.text('2 of 6 sessions'), findsOneWidget);

    await tap(t, find.byTooltip('Sort and filter'));
    await tap(t, find.text('By name'));
    await tap(t, find.text('Blog'));
    await tap(t, find.text('Done'));
    expect(find.text('Mango'), findsNothing);
    expect(find.text('Lemon'), findsOneWidget);

    // Its last session moves on: nothing matches, and one tap shows all.
    AppState.instance.sessions = [for (final e in all) if (e.session.state != 'waiting') e];
    // ignore: invalid_use_of_protected_member, invalid_use_of_visible_for_testing_member
    AppState.instance.notifyListeners();
    await t.pump(const Duration(seconds: 1));
    expect(find.text('No session matches'), findsOneWidget);
    await tap(t, find.text('Show all'));
    expect(find.text('Zebra'), findsOneWidget);

    // A new start: the filter is gone, the order is not.
    await t.pumpWidget(const SizedBox());
    await open(t);
    expect(find.text('All 6'), findsOneWidget);
    expect(t.getTopLeft(find.text('apple')).dy, lessThan(t.getTopLeft(find.text('Zebra')).dy));
    await t.pumpWidget(const SizedBox());
  });
}
