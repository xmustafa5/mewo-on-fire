import 'package:flutter/material.dart';

import '../models.dart';
import '../session_filter.dart';
import 'theme/ember.dart';
import 'theme/glass.dart';
import 'theme/motion.dart';

/// The statuses there are sessions of, with how many: a tap shows only those.
class SessionStatusBar extends StatelessWidget {
  const SessionStatusBar({super.key, required this.sessions, required this.filter, required this.onChanged});

  final List<SessionEntry> sessions;
  final SessionFilter filter;
  final ValueChanged<SessionFilter> onChanged;

  @override
  Widget build(BuildContext context) {
    final counts = filter.counts(sessions);
    final all = counts.values.fold(0, (a, b) => a + b);
    return SingleChildScrollView(
      scrollDirection: Axis.horizontal,
      padding: const EdgeInsets.fromLTRB(16, 4, 16, 4),
      child: Row(
        children: [
          ChoicePill(
            label: 'All $all',
            selected: filter.status == null,
            onTap: () => onChanged(filter.withStatus(null)),
          ),
          for (final s in kSessionStatuses)
            // The chosen one stays when its last session moves on.
            if ((counts[s] ?? 0) > 0 || filter.status == s)
              Padding(
                padding: const EdgeInsets.only(left: 8),
                child: ChoicePill(
                  label: '${HeatChip.label(s)} ${counts[s] ?? 0}',
                  color: Ember.heatOf(s),
                  selected: filter.status == s,
                  onTap: () => onChanged(filter.withStatus(filter.status == s ? null : s)),
                ),
              ),
        ],
      ),
    );
  }
}

/// A round choice; [selected] fills it with its colour.
class ChoicePill extends StatelessWidget {
  const ChoicePill({
    super.key,
    required this.label,
    required this.selected,
    required this.onTap,
    this.color = Ember.amber,
  });

  final String label;
  final bool selected;
  final VoidCallback onTap;
  final Color color;

  @override
  Widget build(BuildContext context) {
    return Semantics(
      button: true,
      selected: selected,
      child: PressScale(
        onTap: onTap,
        child: AnimatedContainer(
          duration: Motion.fast,
          constraints: const BoxConstraints(minHeight: 36),
          padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 8),
          decoration: BoxDecoration(
            color: selected ? color.withValues(alpha: 0.18) : Ember.surface.withValues(alpha: 0.8),
            borderRadius: BorderRadius.circular(999),
            border: Border.all(color: selected ? color.withValues(alpha: 0.7) : Ember.line),
          ),
          child: Text(
            label,
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: Theme.of(context).textTheme.labelMedium?.copyWith(
                  color: selected ? color : Ember.text2,
                  fontSize: 12.5,
                ),
          ),
        ),
      ),
    );
  }
}

/// Sort, project and PC. Every tap counts at once: the list behind follows.
Future<void> showSessionFilterSheet(
  BuildContext context, {
  required List<SessionEntry> sessions,
  required SessionFilter filter,
  required ValueChanged<SessionFilter> onChanged,
}) {
  var now = filter;
  final projects = sessionProjects(sessions);
  final pcs = <String, String>{for (final e in sessions) e.pcId: e.pcName};
  return showModalBottomSheet<void>(
    context: context,
    isScrollControlled: true,
    builder: (ctx) => StatefulBuilder(
      builder: (ctx, setSheet) {
        void set(SessionFilter f) {
          setSheet(() => now = f);
          onChanged(f);
        }

        Widget group(String title, List<Widget> pills) => Padding(
              padding: const EdgeInsets.only(bottom: 20),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    title.toUpperCase(),
                    style: Theme.of(ctx).textTheme.labelSmall?.copyWith(color: Ember.text3, letterSpacing: 1.4),
                  ),
                  const SizedBox(height: 10),
                  Wrap(spacing: 8, runSpacing: 8, children: pills),
                ],
              ),
            );

        return SafeArea(
          child: ConstrainedBox(
            constraints: BoxConstraints(maxHeight: MediaQuery.sizeOf(ctx).height * 0.75),
            child: SingleChildScrollView(
              padding: const EdgeInsets.fromLTRB(20, 0, 20, 16),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  group('Sort', [
                    for (final s in SessionSort.values)
                      ChoicePill(label: s.label, selected: now.sort == s, onTap: () => set(now.withSort(s))),
                  ]),
                  if (projects.length > 1 || now.project != null)
                    group('Project', [
                      ChoicePill(
                        label: 'All projects',
                        selected: now.project == null,
                        onTap: () => set(now.withProject(null)),
                      ),
                      for (final p in projects)
                        ChoicePill(
                          label: p.isEmpty ? 'Unknown project' : p,
                          selected: now.project == p,
                          onTap: () => set(now.withProject(p)),
                        ),
                    ]),
                  if (pcs.length > 1 || now.pcId != null)
                    group('PC', [
                      ChoicePill(label: 'All PCs', selected: now.pcId == null, onTap: () => set(now.withPc(null))),
                      for (final pc in pcs.entries)
                        ChoicePill(
                          label: pc.value.isEmpty ? 'PC' : pc.value,
                          selected: now.pcId == pc.key,
                          onTap: () => set(now.withPc(pc.key)),
                        ),
                    ]),
                  EmberButton(label: 'Done', onPressed: () => Navigator.pop(ctx)),
                ],
              ),
            ),
          ),
        );
      },
    ),
  );
}
