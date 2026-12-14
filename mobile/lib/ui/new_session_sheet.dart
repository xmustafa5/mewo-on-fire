import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../app_state.dart';
import '../models.dart';
import 'chat_screen.dart';
import 'theme/ember.dart';
import 'theme/glass.dart';
import 'theme/motion.dart';

/// "New session" (v1.6; v4.0: in VS Code): pick a PC and one of its
/// projects, write the first message, and VS Code on that PC opens a new
/// Claude Code session there, starting first when it is closed. The chat
/// opens on the phone once the session has the message.
/// [pcId] and [cwd] preset the PC and the project.
Future<void> showNewSessionSheet(BuildContext context, {String pcId = '', String cwd = ''}) {
  return showModalBottomSheet<void>(
    context: context,
    isScrollControlled: true,
    builder: (ctx) => _NewSessionSheet(pcId: pcId, cwd: cwd),
  );
}

class _NewSessionSheet extends StatefulWidget {
  const _NewSessionSheet({required this.pcId, required this.cwd});

  final String pcId;
  final String cwd;

  @override
  State<_NewSessionSheet> createState() => _NewSessionSheetState();
}

class _NewSessionSheetState extends State<_NewSessionSheet> {
  final AppState _state = AppState.instance;
  final TextEditingController _text = TextEditingController();
  String _pcId = '';
  String _cwd = '';
  bool _busy = false;
  bool _loading = false;
  String _error = '';

  /// Projects shown as chips.
  static const int _maxProjects = 12;

  @override
  void initState() {
    super.initState();
    _pcId = widget.pcId.isNotEmpty && _state.pcs.any((pc) => pc.id == widget.pcId)
        ? widget.pcId
        : (_state.pcs.isEmpty ? '' : _state.pcs.first.id);
    _cwd = widget.cwd;
    _text.addListener(() => setState(() {}));
    if (_cwd.isEmpty) _pickDefault();
    if (!_state.projectsKnown) _load();
  }

  Future<void> _load() async {
    setState(() => _loading = true);
    await _state.refreshProjects();
    if (!mounted) return;
    setState(() {
      _loading = false;
      if (_cwd.isEmpty) _pickDefault();
    });
  }

  /// The PC's most recent project Claude Code trusts.
  void _pickDefault() {
    for (final p in _state.projectsOf(_pcId)) {
      if (p.trusted) {
        _cwd = p.cwd;
        return;
      }
    }
  }

  @override
  void dispose() {
    _text.dispose();
    super.dispose();
  }

  /// The chosen PC's projects, newest first, with the preset one first when
  /// it is not among them.
  List<PcProject> get _projects {
    final all = _state.projectsOf(_pcId);
    final out = all.take(_maxProjects).toList();
    if (_cwd.isNotEmpty && !out.any((p) => p.cwd == _cwd)) {
      final known = all.where((p) => p.cwd == _cwd);
      out.insert(0, known.isNotEmpty
          ? known.first
          : PcProject(cwd: _cwd, name: _cwd.split('/').where((p) => p.isNotEmpty).lastOrNull ?? _cwd, sessions: 0, lastTs: 0, trusted: true, live: 0));
    }
    return out;
  }

  Future<void> _start() async {
    if (_busy) return;
    FocusManager.instance.primaryFocus?.unfocus();
    HapticFeedback.mediumImpact();
    setState(() {
      _busy = true;
      _error = '';
    });
    final pcId = _pcId;
    final r = await _state.newSession(pcId, cwd: _cwd, prompt: _text.text);
    if (!mounted) return;
    if (r.error.isNotEmpty) {
      setState(() {
        _busy = false;
        _error = r.error;
      });
      return;
    }
    HapticFeedback.heavyImpact();
    final nav = Navigator.of(context);
    final messenger = ScaffoldMessenger.of(context);
    nav.pop();
    if (r.sessionId.isNotEmpty) {
      nav.push(ChatScreen.route(pcId, r.sessionId));
    } else {
      messenger.showSnackBar(SnackBar(content: Text('VS Code on ${_state.pcNameFor(pcId)} started it.')));
    }
  }

  Widget _chip({required bool selected, required Color color, required Widget child, required VoidCallback onTap}) {
    return PressScale(
      onTap: onTap,
      child: AnimatedContainer(
        duration: Motion.base,
        curve: Motion.easeOut,
        padding: const EdgeInsets.fromLTRB(12, 8, 12, 8),
        decoration: BoxDecoration(
          color: selected ? color.withValues(alpha: 0.14) : Ember.surface2.withValues(alpha: 0.9),
          borderRadius: BorderRadius.circular(999),
          border: Border.all(color: selected ? color.withValues(alpha: 0.7) : Ember.line),
        ),
        child: child,
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    final pcs = _state.pcs;
    final projects = _projects;
    final chosen = projects.where((p) => p.cwd == _cwd);
    final canStart = !_busy && _pcId.isNotEmpty && _cwd.isNotEmpty && (chosen.isEmpty || chosen.first.trusted) && _text.text.trim().isNotEmpty;
    return Padding(
      padding: EdgeInsets.only(bottom: MediaQuery.viewInsetsOf(context).bottom),
      child: SafeArea(
        child: SingleChildScrollView(
          padding: const EdgeInsets.fromLTRB(20, 0, 20, 16),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Row(
                children: [
                  const IconTile(icon: Icons.add_rounded, color: Ember.amber, size: 36, iconSize: 20),
                  const SizedBox(width: 12),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text('New session', style: t.titleMedium),
                        Text('VS Code on the PC opens it with your first message, even when it is closed.',
                            style: t.bodySmall?.copyWith(color: Ember.text2)),
                      ],
                    ),
                  ),
                ],
              ),
              if (pcs.length > 1) ...[
                const SizedBox(height: 18),
                Text('PC', style: t.labelSmall?.copyWith(color: Ember.text3, letterSpacing: 1.2)),
                const SizedBox(height: 8),
                Wrap(
                  spacing: 8,
                  runSpacing: 8,
                  children: [
                    for (final pc in pcs)
                      _chip(
                        selected: pc.id == _pcId,
                        color: Ember.ok,
                        onTap: _busy
                            ? () {}
                            : () => setState(() {
                                  _pcId = pc.id;
                                  _cwd = '';
                                  _pickDefault();
                                }),
                        child: Text(pc.name, style: t.labelLarge?.copyWith(fontSize: 13)),
                      ),
                  ],
                ),
              ],
              const SizedBox(height: 18),
              Text('PROJECT', style: t.labelSmall?.copyWith(color: Ember.text3, letterSpacing: 1.2)),
              const SizedBox(height: 8),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: [
                  for (final p in projects)
                    _chip(
                      selected: _cwd == p.cwd,
                      color: p.trusted ? Ember.amber : Ember.text3,
                      onTap: _busy
                          ? () {}
                          : () => setState(() {
                                _cwd = p.cwd;
                                _error = p.trusted
                                    ? ''
                                    : 'Claude Code does not trust ${p.name} yet. Open it once in VS Code on the PC and choose Trust folder; then start sessions here.';
                              }),
                      child: Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          if (!p.trusted) ...[
                            const Icon(Icons.lock_outline_rounded, size: 13, color: Ember.text3),
                            const SizedBox(width: 5),
                          ],
                          Text(p.name, style: t.labelLarge?.copyWith(fontSize: 13, color: p.trusted ? null : Ember.text3)),
                        ],
                      ),
                    ),
                ],
              ),
              if (projects.isEmpty)
                Padding(
                  padding: const EdgeInsets.only(top: 2),
                  child: Text(
                    _loading
                        ? 'Asking the PC for its projects…'
                        : (_state.projectsErrorOf(_pcId).isNotEmpty
                            ? _state.projectsErrorOf(_pcId)
                            : 'No projects yet: open a folder in VS Code on the PC and talk to Claude there once.'),
                    style: t.bodySmall?.copyWith(color: Ember.text2),
                  ),
                ),
              if (_cwd.isNotEmpty)
                Padding(
                  padding: const EdgeInsets.only(top: 6),
                  child: Text(_cwd,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: t.labelSmall?.copyWith(color: Ember.text3, fontFamily: Ember.mono(context), fontWeight: FontWeight.w400, letterSpacing: 0)),
                ),
              const SizedBox(height: 18),
              Text('FIRST MESSAGE', style: t.labelSmall?.copyWith(color: Ember.text3, letterSpacing: 1.2)),
              const SizedBox(height: 8),
              TextField(
                controller: _text,
                autofocus: true,
                minLines: 3,
                maxLines: 8,
                enabled: !_busy,
                textCapitalization: TextCapitalization.sentences,
                decoration: const InputDecoration(hintText: 'What should Claude do?'),
              ),
              if (_error.isNotEmpty)
                Padding(
                  padding: const EdgeInsets.only(top: 10),
                  child: Row(
                    children: [
                      const Icon(Icons.error_outline_rounded, size: 16, color: Ember.danger),
                      const SizedBox(width: 8),
                      Expanded(child: Text(_error, style: t.bodySmall?.copyWith(color: Ember.danger))),
                    ],
                  ),
                ),
              const SizedBox(height: 16),
              EmberButton(
                label: 'Start session',
                icon: Icons.play_arrow_rounded,
                expand: true,
                shimmer: true,
                busy: _busy,
                onPressed: canStart ? _start : null,
              ),
              const SizedBox(height: 6),
              Text(
                _busy
                    ? 'Opening VS Code on ${_state.pcNameFor(_pcId)}… This can take a minute when VS Code was closed.'
                    : 'Needs VS Code with the Claude Code extension on the PC. The session opens in its window for this project.',
                style: t.labelSmall?.copyWith(color: Ember.text3, fontWeight: FontWeight.w400, letterSpacing: 0),
              ),
            ],
          ),
        ),
      ),
    );
  }
}
