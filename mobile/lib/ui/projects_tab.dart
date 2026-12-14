import 'package:flutter/material.dart';

import '../app_state.dart';
import '../models.dart';
import 'history_tab.dart' show relativeTime;
import 'project_screen.dart';
import 'theme/ember.dart';
import 'theme/glass.dart';
import 'theme/motion.dart';

/// The folders Claude Code has sessions in, on every paired PC (PROTOCOL.md
/// v4.0), as slivers for the Sessions tab. A tap opens the project: its
/// sessions, old and running, and a new one in VS Code.
List<Widget> projectSlivers(BuildContext context, AppState state) {
  final t = Theme.of(context).textTheme;
  final errors = [
    for (final pc in state.pcs)
      if (state.projectsErrorOf(pc.id).isNotEmpty) '${pc.name}: ${state.projectsErrorOf(pc.id)}',
  ];
  final any = state.pcs.any((pc) => state.projectsOf(pc.id).isNotEmpty);
  if (!any) {
    return [
      SliverToBoxAdapter(
        child: EmptyState(
          icon: Icons.folder_open_rounded,
          title: state.pcs.isEmpty
              ? 'Pair a PC first'
              : state.projectsKnown
                  ? 'No projects yet'
                  : 'Asking the PCs…',
          body: errors.isNotEmpty
              ? errors.join('\n')
              : 'Every folder you talk to Claude Code in on a PC shows up here, '
                  'with its sessions. Pick one to see only its sessions.',
        ),
      ),
    ];
  }
  final out = <Widget>[];
  for (final pc in state.pcs) {
    final mine = state.projectsOf(pc.id);
    if (mine.isEmpty) continue;
    if (state.pcs.length > 1) {
      out.add(SliverToBoxAdapter(
        child: Padding(
          padding: const EdgeInsets.fromLTRB(20, 10, 20, 6),
          child: Text(
            '${pc.name.toUpperCase()} · ${mine.length} ${mine.length == 1 ? 'PROJECT' : 'PROJECTS'}',
            style: t.labelSmall?.copyWith(color: Ember.text3, letterSpacing: 1.4),
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
          ),
        ),
      ));
    } else {
      out.add(const SliverToBoxAdapter(child: SizedBox(height: 8)));
    }
    out.add(SliverList.builder(
      itemCount: mine.length,
      itemBuilder: (context, i) => FadeSlideIn(
        key: ValueKey<String>('${pc.id}:${mine[i].cwd}'),
        delay: Motion.stagger(i),
        child: _ProjectCard(pcId: pc.id, project: mine[i]),
      ),
    ));
  }
  if (errors.isNotEmpty) {
    out.add(SliverToBoxAdapter(
      child: Padding(
        padding: const EdgeInsets.fromLTRB(20, 6, 20, 0),
        child: Text(errors.join('\n'), style: t.bodySmall?.copyWith(color: Ember.text3)),
      ),
    ));
  }
  return out;
}

/// A summary line for the page header: every PC's projects together.
String projectsSummary(AppState state) {
  var projects = 0, live = 0;
  for (final pc in state.pcs) {
    for (final p in state.projectsOf(pc.id)) {
      projects++;
      live += p.live;
    }
  }
  if (projects == 0) return state.projectsKnown ? 'No projects yet' : 'Asking the PCs…';
  return [
    '$projects ${projects == 1 ? 'project' : 'projects'}',
    if (live > 0) '$live running',
  ].join(' · ');
}

/// One project: its name, folder, how many sessions it has and when it was
/// last used; a lock when Claude Code does not trust the folder yet.
class _ProjectCard extends StatelessWidget {
  const _ProjectCard({required this.pcId, required this.project});
  final String pcId;
  final PcProject project;

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    final p = project;
    final lit = p.live > 0;
    return GlassCard(
      margin: const EdgeInsets.fromLTRB(16, 0, 16, 10),
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 12),
      glow: lit ? Ember.amber : null,
      borderColor: lit ? Ember.amber.withValues(alpha: 0.3) : null,
      onTap: () => Navigator.of(context).push(ProjectScreen.route(pcId, p)),
      child: Row(
        children: [
          IconTile(
            icon: p.trusted ? Icons.folder_rounded : Icons.lock_outline_rounded,
            color: p.trusted ? Ember.amber : Ember.text3,
            size: 38,
            iconSize: 19,
          ),
          const SizedBox(width: 12),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(p.name, maxLines: 1, overflow: TextOverflow.ellipsis, style: t.titleSmall?.copyWith(fontSize: 15)),
                const SizedBox(height: 2),
                Text(
                  p.cwd,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: t.labelSmall?.copyWith(color: Ember.text3, fontFamily: Ember.mono(context), fontWeight: FontWeight.w400, letterSpacing: 0),
                ),
                const SizedBox(height: 6),
                Text(
                  [
                    '${p.sessions} ${p.sessions == 1 ? 'session' : 'sessions'}',
                    if (p.lastTs > 0) relativeTime(p.time),
                    if (!p.trusted) 'not trusted yet',
                  ].join(' · '),
                  style: t.labelSmall?.copyWith(color: Ember.text2),
                ),
              ],
            ),
          ),
          if (lit) ...[
            const SizedBox(width: 8),
            Container(
              padding: const EdgeInsets.fromLTRB(8, 3, 9, 3),
              decoration: BoxDecoration(
                color: Ember.amber.withValues(alpha: 0.13),
                borderRadius: BorderRadius.circular(999),
                border: Border.all(color: Ember.amber.withValues(alpha: 0.4)),
              ),
              child: Text('${p.live} running', style: t.labelSmall?.copyWith(color: Ember.amber)),
            ),
          ],
          const SizedBox(width: 4),
          const Icon(Icons.chevron_right_rounded, color: Ember.text3, size: 20),
        ],
      ),
    );
  }
}
