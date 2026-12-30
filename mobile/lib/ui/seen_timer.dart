import 'dart:async';

import 'package:flutter/widgets.dart';

/// Repeats a piece of work only while somebody can see the widget: the app
/// is in front, and so are its tab and its screen (a [TickerMode] that is
/// off means another tab, or a screen on top of this one). When it shows
/// again after the time is up, the work is done at once.
mixin SeenTimer<T extends StatefulWidget> on State<T> {
  Timer? _due;
  Duration _every = Duration.zero;
  VoidCallback? _work;
  final Stopwatch _since = Stopwatch();
  AppLifecycleListener? _life;
  bool _tabSeen = true;

  /// Does [work] now and then every [every], in place of what was repeated
  /// before.
  void repeatWhileSeen(Duration every, VoidCallback work) {
    _every = every;
    _work = work;
    _do();
  }

  void stopRepeating() {
    _work = null;
    _due?.cancel();
  }

  void _do() {
    _since
      ..reset()
      ..start();
    _work?.call();
    _arm();
  }

  void _arm() {
    _due?.cancel();
    if (_work == null || !_tabSeen || !appSeen()) return;
    final left = _every - _since.elapsed;
    _due = Timer(left.isNegative ? Duration.zero : left, () {
      if (mounted) _do();
    });
  }

  @override
  void initState() {
    super.initState();
    _life = AppLifecycleListener(onStateChange: (_) => _arm());
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    final seen = TickerMode.valuesOf(context).enabled;
    if (seen == _tabSeen) return;
    _tabSeen = seen;
    _arm();
  }

  @override
  void dispose() {
    _due?.cancel();
    _life?.dispose();
    super.dispose();
  }
}

/// Whether the app is on the screen. `inactive` still is: the notification
/// shade is open, or a call comes in.
bool appSeen() {
  final s = WidgetsBinding.instance.lifecycleState;
  return s == null || s == AppLifecycleState.resumed || s == AppLifecycleState.inactive;
}
