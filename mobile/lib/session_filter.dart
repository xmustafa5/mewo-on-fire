import 'models.dart';

/// The order of the Sessions list. The name is what is stored on the phone.
enum SessionSort {
  newest('Newest first'),
  needsYou('Needs you first'),
  project('By project'),
  name('By name');

  const SessionSort(this.label);
  final String label;

  static SessionSort parse(String? name) =>
      SessionSort.values.firstWhere((e) => e.name == name, orElse: () => SessionSort.newest);
}

/// What a session can show as, the ones that want you first.
const List<String> kSessionStatuses = <String>[
  SessionState.waiting,
  SessionState.working,
  SessionState.failed,
  SessionState.idle,
  SessionState.stopped,
  SessionState.ended,
];

/// The status [e] is counted under: one of [kSessionStatuses]. A status this
/// app does not know shows as finished, as on its card.
String sessionStatus(SessionEntry e) =>
    kSessionStatuses.contains(e.session.status) ? e.session.status : SessionState.idle;

/// Which sessions the list shows, and in what order. Null shows them all.
class SessionFilter {
  const SessionFilter({this.status, this.project, this.pcId, this.sort = SessionSort.newest});

  final String? status;
  final String? project; // '' = the sessions without one
  final String? pcId;
  final SessionSort sort;

  /// Whether it can leave sessions out.
  bool get narrows => status != null || project != null || pcId != null;

  SessionFilter withStatus(String? v) => SessionFilter(status: v, project: project, pcId: pcId, sort: sort);
  SessionFilter withProject(String? v) => SessionFilter(status: status, project: v, pcId: pcId, sort: sort);
  SessionFilter withPc(String? v) => SessionFilter(status: status, project: project, pcId: v, sort: sort);
  SessionFilter withSort(SessionSort v) => SessionFilter(status: status, project: project, pcId: pcId, sort: v);

  /// Shows everything again; the order stays.
  SessionFilter cleared() => SessionFilter(sort: sort);

  bool _inPlace(SessionEntry e) =>
      (project == null || e.session.project == project) && (pcId == null || e.pcId == pcId);

  /// How many sessions each status has in the chosen project and PC.
  Map<String, int> counts(List<SessionEntry> all) {
    final out = <String, int>{};
    for (final e in all) {
      if (_inPlace(e)) out.update(sessionStatus(e), (n) => n + 1, ifAbsent: () => 1);
    }
    return out;
  }

  /// The sessions to show. Within a project or a status: newest first.
  List<SessionEntry> apply(List<SessionEntry> all) {
    int newest(SessionEntry a, SessionEntry b) {
      final c = b.session.lastTs.compareTo(a.session.lastTs);
      return c != 0 ? c : a.key.compareTo(b.key);
    }

    int text(String a, String b) {
      // The nameless last.
      if (a.isEmpty != b.isEmpty) return a.isEmpty ? 1 : -1;
      return a.toLowerCase().compareTo(b.toLowerCase());
    }

    int order(SessionEntry a, SessionEntry b) => switch (sort) {
          SessionSort.newest => 0,
          SessionSort.needsYou =>
            kSessionStatuses.indexOf(sessionStatus(a)).compareTo(kSessionStatuses.indexOf(sessionStatus(b))),
          SessionSort.project => text(a.session.project, b.session.project),
          SessionSort.name => text(a.session.displayTitle, b.session.displayTitle),
        };

    return <SessionEntry>[
      for (final e in all)
        if (_inPlace(e) && (status == null || sessionStatus(e) == status)) e,
    ]..sort((a, b) {
        final c = order(a, b);
        return c != 0 ? c : newest(a, b);
      });
  }
}

/// The projects of [all], by name; sessions without one count as ''.
List<String> sessionProjects(List<SessionEntry> all) =>
    <String>{for (final e in all) e.session.project}.toList()
      ..sort((a, b) => a.isEmpty != b.isEmpty ? (a.isEmpty ? 1 : -1) : a.toLowerCase().compareTo(b.toLowerCase()));
