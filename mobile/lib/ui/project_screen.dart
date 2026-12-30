import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../app_state.dart';
import '../models.dart';
import 'chat_screen.dart';
import 'history_tab.dart' show relativeTime;
import 'new_session_sheet.dart';
import 'theme/ember.dart';
import 'theme/flame.dart';
import 'theme/glass.dart';
import 'theme/motion.dart';

/// One project on one PC (PROTOCOL.md v4.0): every Claude Code session that
/// started in its folder, newest first. A running one opens its chat; an
/// old one opens its chat to read, and from there in VS Code on the PC.
/// "New session" opens a new one in VS Code, in this folder.
class ProjectScreen extends StatefulWidget {
  const ProjectScreen({super.key, required this.pcId, required this.project});

  final String pcId;
  final PcProject project;

  static Route<void> route(String pcId, PcProject project) =>
      MaterialPageRoute<void>(builder: (_) => ProjectScreen(pcId: pcId, project: project));

  @override
  State<ProjectScreen> createState() => _ProjectScreenState();
}

class _ProjectScreenState extends State<ProjectScreen> {
  final AppState _state = AppState.instance;
  ProjectSessions? _data;
  bool _loading = false;

  @override
  void initState() {
    super.initState();
    _load();
  }

  Future<void> _load() async {
    if (_loading) return;
    setState(() => _loading = true);
    final r = await _state.projectSessions(widget.pcId, widget.project.cwd);
    if (!mounted) return;
    setState(() {
      _loading = false;
      // A failed refresh keeps what was shown.
      if (r.error.isEmpty || _data == null || _data!.sessions.isEmpty) _data = r;
    });
  }

  bool get _trusted => _data == null ? widget.project.trusted : (_data!.error.isEmpty ? _data!.trusted : widget.project.trusted);

  /// The state the PC pushes for a session, fresher than the list's.
  String _stateOf(ProjectSession s) => _state.findSession(widget.pcId, s.id)?.session.state ?? s.state;

  /// What its chip shows (v4.4).
  String _statusOf(ProjectSession s) =>
      _state.findSession(widget.pcId, s.id)?.session.status ?? SessionState.statusOf(s.state, s.outcome);

  Future<void> _newSession() async {
    HapticFeedback.selectionClick();
    await showNewSessionSheet(context, pcId: widget.pcId, cwd: widget.project.cwd);
    if (mounted) _load();
  }

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: _state,
      builder: (context, _) {
        final t = Theme.of(context).textTheme;
        final p = widget.project;
        final data = _data;
        final sessions = data?.sessions ?? const <ProjectSession>[];
        final sub = [
          _state.pcNameFor(widget.pcId),
          if (data != null && data.error.isEmpty) '${sessions.length} ${sessions.length == 1 ? 'session' : 'sessions'}',
        ].join(' · ');
        return Scaffold(
          backgroundColor: Colors.transparent,
          extendBodyBehindAppBar: true,
          appBar: GlassTopBar(
            title: Text(p.name),
            subtitle: Text(sub),
            actions: [
              GhostIconButton(icon: Icons.refresh_rounded, tooltip: 'Refresh', onPressed: _loading ? null : _load),
              GhostIconButton(
                icon: Icons.add_rounded,
                tooltip: 'New session in VS Code',
                color: Ember.amber,
                onPressed: _trusted ? _newSession : null,
              ),
            ],
          ),
          body: EmberBackground(
            animate: false,
            child: Builder(
              builder: (context) {
                final top = MediaQuery.paddingOf(context).top + 8;
                final bottom = 32 + MediaQuery.paddingOf(context).bottom;
                return RefreshIndicator(
                  color: Ember.amber,
                  backgroundColor: Ember.surface2,
                  edgeOffset: top,
                  onRefresh: _load,
                  child: ListView.builder(
                    physics: const AlwaysScrollableScrollPhysics(parent: BouncingScrollPhysics()),
                    padding: EdgeInsets.fromLTRB(16, top, 16, bottom),
                    itemCount: sessions.length + 1,
                    itemBuilder: (context, i) {
                      if (i == 0) return _head(context, t, data);
                      final s = sessions[i - 1];
                      return FadeSlideIn(
                        key: ValueKey<String>(s.id),
                        delay: Motion.stagger(i - 1),
                        child: _SessionRow(pcId: widget.pcId, session: s, state: _stateOf(s), status: _statusOf(s)),
                      );
                    },
                  ),
                );
              },
            ),
          ),
        );
      },
    );
  }

  /// The folder, the New session button, and why the list is empty.
  Widget _head(BuildContext context, TextTheme t, ProjectSessions? data) {
    final p = widget.project;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(4, 4, 4, 12),
            child: Text(
              p.cwd,
              style: t.labelSmall?.copyWith(color: Ember.text3, fontFamily: Ember.mono(context), fontWeight: FontWeight.w400, letterSpacing: 0),
            ),
          ),
          if (_trusted)
            EmberButton(
              label: 'New session in VS Code',
              icon: Icons.add_rounded,
              expand: true,
              shimmer: true,
              onPressed: _newSession,
            )
          else
            GlassCard(
              padding: const EdgeInsets.fromLTRB(14, 12, 14, 12),
              child: Row(
                children: [
                  const Icon(Icons.lock_outline_rounded, size: 18, color: Ember.text3),
                  const SizedBox(width: 12),
                  Expanded(
                    child: Text(
                      'Claude Code does not trust this folder yet. Open it once in VS Code on the PC and choose Trust folder; then start sessions here.',
                      style: t.bodySmall?.copyWith(color: Ember.text2),
                    ),
                  ),
                ],
              ),
            ),
          if (data == null || (_loading && data.sessions.isEmpty))
            const Padding(
              padding: EdgeInsets.only(top: 40),
              child: Center(child: SizedBox(width: 22, height: 22, child: CircularProgressIndicator(strokeWidth: 2, color: Ember.amber))),
            )
          else if (data.error.isNotEmpty)
            Padding(
              padding: const EdgeInsets.fromLTRB(4, 16, 4, 0),
              child: Text(data.error, style: t.bodySmall?.copyWith(color: Ember.danger)),
            )
          else if (data.sessions.isEmpty)
            Padding(
              padding: const EdgeInsets.fromLTRB(4, 16, 4, 0),
              child: Text('No sessions in this folder yet.', style: t.bodySmall?.copyWith(color: Ember.text2)),
            ),
        ],
      ),
    );
  }
}

/// One session of the project: its title, how it began, when it was last
/// used, and its state while it runs.
class _SessionRow extends StatelessWidget {
  const _SessionRow({required this.pcId, required this.session, required this.state, required this.status});
  final String pcId;
  final ProjectSession session;
  final String state;
  final String status;

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    final s = session;
    final live = state.isNotEmpty && state != SessionState.ended;
    final heat = Ember.heatOf(state.isEmpty ? SessionState.ended : status);
    final title = s.displayTitle;
    final prompt = s.firstPrompt.replaceAll(RegExp(r'\s+'), ' ').trim();
    return GlassCard(
      margin: const EdgeInsets.only(bottom: 10),
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 12),
      glow: live && state != SessionState.idle ? heat : null,
      borderColor: live ? heat.withValues(alpha: 0.35) : null,
      onTap: () => Navigator.of(context).push(ChatScreen.route(pcId, s.id)),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Expanded(
                child: Text(title, maxLines: 2, overflow: TextOverflow.ellipsis, style: t.titleSmall?.copyWith(fontSize: 15, height: 1.25)),
              ),
              if (live) ...[
                const SizedBox(width: 10),
                HeatChip(state: status, compact: true),
              ],
            ],
          ),
          if (prompt.isNotEmpty && prompt != title) ...[
            const SizedBox(height: 6),
            Text(prompt, maxLines: 2, overflow: TextOverflow.ellipsis, style: t.bodySmall?.copyWith(color: Ember.text2)),
          ],
          const SizedBox(height: 8),
          Row(
            children: [
              if (s.lastTs > 0) ...[
                const Icon(Icons.schedule_rounded, size: 12, color: Ember.text3),
                const SizedBox(width: 4),
                Text(relativeTime(s.time), style: t.labelSmall?.copyWith(color: Ember.text3)),
              ],
              const Spacer(),
              Text(s.id.length > 8 ? s.id.substring(0, 8) : s.id,
                  style: t.labelSmall?.copyWith(color: Ember.text3, fontFamily: Ember.mono(context), fontWeight: FontWeight.w400, letterSpacing: 0)),
            ],
          ),
        ],
      ),
    );
  }
}
