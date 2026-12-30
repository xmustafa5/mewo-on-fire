import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:mewo_on_fire/ui/seen_timer.dart';

int asked = 0;

class _Probe extends StatefulWidget {
  const _Probe();
  @override
  State<_Probe> createState() => _ProbeState();
}

class _ProbeState extends State<_Probe> with SeenTimer {
  @override
  void initState() {
    super.initState();
    repeatWhileSeen(const Duration(milliseconds: 200), () => asked++);
  }

  @override
  Widget build(BuildContext context) => const SizedBox();
}

Widget _tab(bool front) => TickerMode(enabled: front, child: const _Probe());

void main() {
  // SeenTimer measures with a Stopwatch, which a widget test's clock does not
  // move: real time, short periods.
  Future<void> real(WidgetTester t, int ms) => t.runAsync(() => Future<void>.delayed(Duration(milliseconds: ms)));

  testWidgets('asks only while its tab is in front and the app is seen', (t) async {
    asked = 0;
    await t.runAsync(() async => t.pumpWidget(_tab(true)));
    expect(asked, 1);
    await real(t, 700);
    final running = asked;
    expect(running, inInclusiveRange(3, 5));

    // Another tab, or a screen on top.
    await t.runAsync(() async => t.pumpWidget(_tab(false)));
    await real(t, 700);
    expect(asked, running);

    // Back, and late: at once, not after another period.
    await t.runAsync(() async => t.pumpWidget(_tab(true)));
    await real(t, 60);
    expect(asked, running + 1);

    // The app goes to the background and comes back.
    void app(AppLifecycleState s) => t.binding.handleAppLifecycleStateChanged(s);
    await t.runAsync(() async {
      app(AppLifecycleState.inactive);
      app(AppLifecycleState.hidden);
      app(AppLifecycleState.paused);
    });
    await real(t, 700);
    expect(asked, running + 1);
    await t.runAsync(() async {
      app(AppLifecycleState.hidden);
      app(AppLifecycleState.inactive);
      app(AppLifecycleState.resumed);
    });
    await real(t, 60);
    expect(asked, running + 2);

    // Gone with its screen.
    await t.runAsync(() async => t.pumpWidget(const SizedBox()));
    await real(t, 500);
    expect(asked, running + 2);
  });

  testWidgets('a screen on top stops the one below, a sheet does not', (t) async {
    asked = 0;
    late BuildContext below;
    await t.runAsync(() async => t.pumpWidget(MaterialApp(home: Builder(builder: (c) {
      below = c;
      return const _Probe();
    }))));
    Navigator.of(below).push(MaterialPageRoute<void>(builder: (_) => const Scaffold()));
    await t.pumpAndSettle();
    final covered = asked;
    await real(t, 700);
    expect(asked, covered);
    Navigator.of(below).pop();
    await t.runAsync(() async => t.pump());
    await t.runAsync(() async => t.pumpAndSettle());
    await real(t, 60);
    expect(asked, greaterThan(covered));
  });
}
