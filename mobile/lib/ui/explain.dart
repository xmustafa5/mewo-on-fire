import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../app_state.dart';
import 'chat_screen.dart';
import 'theme/glass.dart';

/// v4.16: a new Claude Code session on the PC checks the latest changes and
/// explains [text], what session [sessionId] asks or wrote. That session is
/// not told. Its chat opens here when it started; when the screen that asked
/// is gone by then, or another one is over it, nothing jumps in front.
Future<void> explainInNewSession(BuildContext context, {required String pcId, required String sessionId, required String text}) async {
  final state = AppState.instance;
  final messenger = ScaffoldMessenger.of(context);
  final pc = state.pcNameFor(pcId);
  HapticFeedback.mediumImpact();
  messenger.showSnackBar(SnackBar(content: Text('Opening a new session on $pc that explains it…')));
  final r = await state.explain(pcId, sessionId, text);
  messenger.hideCurrentSnackBar();
  if (r.error.isNotEmpty) {
    messenger.showSnackBar(SnackBar(content: Text(r.error)));
  } else if (r.sessionId.isNotEmpty && context.mounted && (ModalRoute.of(context)?.isCurrent ?? false)) {
    unawaited(Navigator.of(context).push(ChatScreen.route(pcId, r.sessionId)));
  } else {
    messenger.showSnackBar(SnackBar(content: Text('A new session on $pc explains it. It shows up under Sessions.')));
  }
}

/// "Explain in a new session", under a question or Claude's last reply.
class ExplainButton extends StatelessWidget {
  const ExplainButton({super.key, required this.busy, required this.onPressed});

  final bool busy;
  final VoidCallback onPressed;

  @override
  Widget build(BuildContext context) => Align(
        alignment: AlignmentDirectional.centerStart,
        child: EmberButton(
          label: 'Explain in a new session',
          icon: Icons.lightbulb_outline_rounded,
          small: true,
          style: EmberButtonStyle.ghost,
          busy: busy,
          onPressed: busy ? null : onPressed,
        ),
      );
}
