import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:url_launcher/url_launcher.dart';

import '../app_state.dart';
import '../models.dart';
import 'chat_screen.dart';
import 'history_tab.dart' show SheetAction, relativeTime;
import 'home_screen.dart' show EmberTabBar;
import 'theme/ember.dart';
import 'theme/glass.dart';
import 'theme/motion.dart';

/// How much of the message a reply answers is quoted to the session.
const int _replyQuote = 160;

/// v4.9: what the session gets when the user pastes a person's answer. The
/// words come first, as the chat and the echo in the editor show the start;
/// the end says whose words they are and which message they answer. The
/// console builds the same text (dashboard/index.html, `replyText`).
String outboxReplyText(OutboxItem item, String reply) {
  final words = reply.trim();
  if (words.isEmpty) return '';
  final who = item.to.trim().isEmpty ? 'They' : item.person;
  final via = item.via.trim().isEmpty ? '' : ' (${item.via.trim()})';
  final asked = item.text.trim().replaceAll(RegExp(r'\s+'), ' ').runes.toList();
  final quote = asked.length > _replyQuote
      ? '${String.fromCharCodes(asked.take(_replyQuote)).trimRight()}…'
      : String.fromCharCodes(asked);
  final answers = quote.isEmpty ? '' : ' They answer the message you wrote for them: "$quote"';
  return '$who replied$via:\n\n$words\n\n(These are their words, pasted by me.$answers)';
}

/// How much of a message a card shows before it is tapped open.
const int _collapsedLines = 8;

/// An app a message can be handed to, told from the channel Claude named.
enum _Channel {
  whatsapp('WhatsApp', Icons.chat_outlined, Ember.ok),
  email('Email', Icons.mail_outline_rounded, Ember.mewoSoft),
  sms('SMS', Icons.sms_outlined, Ember.amber),
  telegram('Telegram', Icons.near_me_outlined, Ember.mewoSoft);

  const _Channel(this.label, this.icon, this.color);

  final String label;
  final IconData icon;
  final Color color;

  /// The app for a channel as Claude wrote it, or null when the phone has
  /// no way to open that channel with a text.
  static _Channel? of(String via) => switch (via.trim().toLowerCase()) {
        'whatsapp' || 'wa' => whatsapp,
        'email' || 'mail' || 'e-mail' || 'gmail' || 'outlook' => email,
        'sms' || 'text' || 'imessage' => sms,
        'telegram' => telegram,
        _ => null,
      };

  /// The link that opens the app with [text] ready to send; the user picks
  /// the recipient there.
  Uri link(String text) {
    switch (this) {
      case _Channel.whatsapp:
        return Uri.parse('https://wa.me/?text=${Uri.encodeComponent(text)}');
      case _Channel.email:
        // A mail body breaks its lines with CR LF (RFC 6068).
        final body = text.replaceAll('\r\n', '\n').replaceAll('\n', '\r\n');
        return Uri.parse('mailto:?body=${Uri.encodeComponent(body)}');
      case _Channel.sms:
        // Messages on iOS reads the body after `&`, Android after `?`.
        return Uri.parse('sms:${Platform.isIOS ? '&' : '?'}body=${Uri.encodeComponent(text)}');
      case _Channel.telegram:
        return Uri.parse('https://t.me/share/url?url=&text=${Uri.encodeComponent(text)}');
    }
  }
}

/// The direction a text reads in, told by its first letter: an Arabic
/// message is laid out right to left, whatever the app's own language.
TextDirection _directionOf(String text) {
  for (final r in text.runes) {
    // Hebrew, Arabic and their neighbours, their presentation forms, and
    // the right-to-left scripts of the higher planes.
    if ((r >= 0x0590 && r <= 0x08FF) ||
        (r >= 0xFB1D && r <= 0xFDFF) ||
        (r >= 0xFE70 && r <= 0xFEFF) ||
        (r >= 0x10800 && r <= 0x10FFF) ||
        (r >= 0x1E800 && r <= 0x1EFFF)) {
      return TextDirection.rtl;
    }
    // Any other letter; digits, punctuation, symbols and emoji decide nothing.
    if ((r >= 0x41 && r <= 0x5A) ||
        (r >= 0x61 && r <= 0x7A) ||
        (r >= 0xC0 && r <= 0x1FFF) ||
        (r >= 0x2C00 && r <= 0xFAFF)) {
      return TextDirection.ltr;
    }
  }
  return TextDirection.ltr;
}

/// One person and what there is to show of theirs, newest first.
class _Person {
  const _Person({required this.key, required this.name, required this.unsent, required this.entries});

  /// What groups their messages ([OutboxItem.personKey]).
  final String key;

  /// The name as the newest message spells it.
  final String name;
  final int unsent;
  final List<OutboxEntry> entries;
}

/// A row of the list: a person's heading, or one of their messages.
class _Row {
  const _Row.person(_Person this.person) : entry = null;
  const _Row.message(OutboxEntry this.entry) : person = null;

  final _Person? person;
  final OutboxEntry? entry;

  /// Stays the same while the row moves up or down the list.
  String get key => person != null ? 'p:${person!.key}' : 'm:${entry!.key}';
}

/// The messages grouped by person, people A→Z, for one state of the list
/// and of the "show sent" switch.
class _OutboxView {
  _OutboxView(this.source, {required this.showSent}) {
    final groups = <String, List<OutboxEntry>>{};
    for (final e in source) {
      (groups[e.item.personKey] ??= <OutboxEntry>[]).add(e);
    }
    var unsent = 0;
    var unsentPeople = 0;
    for (final g in groups.entries) {
      final all = g.value..sort((a, b) => b.item.ts.compareTo(a.item.ts));
      final waiting = <OutboxEntry>[for (final e in all) if (!e.item.sent) e];
      unsent += waiting.length;
      if (waiting.isNotEmpty) unsentPeople++;
      final shown = showSent ? all : waiting;
      if (shown.isEmpty) continue;
      people.add(_Person(key: g.key, name: all.first.item.person, unsent: waiting.length, entries: shown));
    }
    people.sort((a, b) => a.key.compareTo(b.key));
    this.unsent = unsent;
    this.unsentPeople = unsentPeople;
  }

  /// The list this was made from ([AppState.outbox], the same object until
  /// it changes).
  final List<OutboxEntry> source;
  final bool showSent;

  /// The people with something to show, by name.
  final List<_Person> people = <_Person>[];
  late final int unsent;
  late final int unsentPeople;

  int get total => source.length;

  bool has(String personKey) => people.any((p) => p.key == personKey);

  /// The rows for everyone, or for one person.
  List<_Row> rows(String? personKey) => <_Row>[
        for (final p in people)
          if (personKey == null || p.key == personKey) ...[
            _Row.person(p),
            for (final e in p.entries) _Row.message(e),
          ],
      ];
}

/// The messages the sessions asked the user to send to other people, by
/// person (PROTOCOL.md v4.3): copy one, open it in its app, mark it sent.
class OutboxTab extends StatefulWidget {
  const OutboxTab({super.key});

  @override
  State<OutboxTab> createState() => _OutboxTabState();
}

class _OutboxTabState extends State<OutboxTab> {
  String? _person; // null = everyone, else a person key
  bool _showSent = false;
  final Set<String> _expanded = <String>{}; // entry keys of the cards tapped open
  _OutboxView? _view;
  Timer? _tick;

  @override
  void initState() {
    super.initState();
    // Refresh relative times.
    _tick = Timer.periodic(const Duration(minutes: 1), (_) {
      if (mounted) setState(() {});
    });
    AppState.instance.addListener(_dropStaleFilter);
  }

  @override
  void dispose() {
    AppState.instance.removeListener(_dropStaleFilter);
    _tick?.cancel();
    super.dispose();
  }

  /// The grouping is made once per change of the list, not on every build.
  _OutboxView _viewOf(List<OutboxEntry> entries) {
    final view = _view;
    if (view != null && identical(view.source, entries) && view.showSent == _showSent) return view;
    return _view = _OutboxView(entries, showSent: _showSent);
  }

  /// The chosen person stays chosen while the list changes, until nothing
  /// of theirs is left to show.
  void _dropStaleFilter() {
    final person = _person;
    if (person == null || _viewOf(AppState.instance.outbox).has(person)) return;
    setState(() => _person = null);
  }

  void _pick(String? personKey) {
    setState(() => _person = personKey);
  }

  void _toggleSent() {
    setState(() {
      _showSent = !_showSent;
      final person = _person;
      if (person != null && !_viewOf(AppState.instance.outbox).has(person)) _person = null;
    });
  }

  void _toggleExpanded(String key) {
    setState(() {
      if (!_expanded.remove(key)) _expanded.add(key);
    });
  }

  void _toast(String text, {SnackBarAction? action}) {
    if (!mounted) return;
    // The newest word replaces what is shown and what still waits its turn.
    ScaffoldMessenger.of(context)
      ..clearSnackBars()
      ..showSnackBar(SnackBar(content: Text(text), action: action, persist: false));
  }

  void _copy(OutboxEntry e) {
    Clipboard.setData(ClipboardData(text: e.item.text));
    _toast('Copied');
  }

  Future<void> _open(_Channel channel, OutboxEntry e) async {
    try {
      if (!await launchUrl(channel.link(e.item.text), mode: LaunchMode.externalApplication)) {
        _toast('Could not open ${channel.label}');
      }
    } catch (_) {
      _toast('Could not open ${channel.label}');
    }
  }

  Future<void> _setSent(OutboxEntry e, bool sent) async {
    final done = AppState.instance.setOutboxSent(e.pcId, e.item.id, sent);
    // With the sent ones hidden the card has left the list by now: the way
    // back is on the snackbar.
    if (sent && !_showSent) {
      _toast('Marked as sent', action: SnackBarAction(label: 'Undo', onPressed: () => _setSent(e, false)));
    }
    final error = await done;
    if (error.isNotEmpty) _toast(error);
  }

  /// v4.9: the person answered; the session that wrote the message gets it.
  Future<void> _reply(OutboxEntry e) async {
    final said = await showModalBottomSheet<String>(
      context: context,
      isScrollControlled: true,
      builder: (_) => OutboxReplySheet(entry: e),
    );
    if (said != null) _toast(said);
  }

  Future<void> _confirmRemove(OutboxEntry e) async {
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Remove this message?'),
        content: Text('It leaves the list here and on ${e.pcName}. The chat of its session keeps it.'),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('Cancel')),
          FilledButton(
            style: FilledButton.styleFrom(backgroundColor: Ember.danger, foregroundColor: Colors.white),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Remove'),
          ),
        ],
      ),
    );
    if (ok != true) return;
    final error = await AppState.instance.removeOutbox(e.pcId, e.item.id);
    _toast(error.isEmpty ? 'Removed' : error);
  }

  void _showActions(OutboxEntry e) {
    final item = e.item;
    final session = item.sessionId.isEmpty ? null : AppState.instance.findSession(e.pcId, item.sessionId);
    showModalBottomSheet<void>(
      context: context,
      // As tall as its actions need, also on a short phone; it scrolls
      // when even that is too much.
      isScrollControlled: true,
      builder: (ctx) => SafeArea(
        child: SingleChildScrollView(
          padding: const EdgeInsets.fromLTRB(16, 0, 16, 16),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Text(
                'To ${item.person}',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: Theme.of(context).textTheme.titleMedium,
              ),
              const SizedBox(height: 14),
              SheetAction(
                icon: Icons.copy_rounded,
                color: Ember.amber,
                title: 'Copy',
                subtitle: 'The whole message, ready to paste',
                onTap: () {
                  Navigator.pop(ctx);
                  _copy(e);
                },
              ),
              if (item.sessionId.isNotEmpty) ...[
                const SizedBox(height: 8),
                SheetAction(
                  icon: Icons.reply_rounded,
                  color: Ember.mewoSoft,
                  title: 'Reply',
                  subtitle: 'Give the session what ${item.person} answered',
                  onTap: () {
                    Navigator.pop(ctx);
                    _reply(e);
                  },
                ),
              ],
              if (session != null) ...[
                const SizedBox(height: 8),
                SheetAction(
                  icon: Icons.forum_outlined,
                  color: Ember.mewo,
                  title: 'Open session',
                  subtitle: session.session.displayTitle,
                  onTap: () {
                    Navigator.pop(ctx);
                    Navigator.of(context).push(ChatScreen.route(e.pcId, item.sessionId));
                  },
                ),
              ],
              const SizedBox(height: 8),
              SheetAction(
                icon: item.sent ? Icons.undo_rounded : Icons.check_rounded,
                color: Ember.ok,
                title: item.sent ? 'Mark not sent' : 'Mark sent',
                onTap: () {
                  Navigator.pop(ctx);
                  _setSent(e, !item.sent);
                },
              ),
              const SizedBox(height: 8),
              SheetAction(
                icon: Icons.delete_outline_rounded,
                color: Ember.danger,
                title: 'Remove',
                subtitle: 'Takes it off the list for good',
                onTap: () {
                  Navigator.pop(ctx);
                  _confirmRemove(e);
                },
              ),
            ],
          ),
        ),
      ),
    );
  }

  static String _summary(_OutboxView view) {
    if (view.unsent == 0) return 'Nothing to send';
    return '${view.unsent} to send · ${view.unsentPeople} ${view.unsentPeople == 1 ? 'person' : 'people'}';
  }

  /// What keeps the list from being current, said once and quietly under it.
  static List<String> _notes(AppState state) {
    if (state.pcs.isEmpty) return const <String>[];
    if (state.loaded && !state.serviceRunning) {
      return const <String>['The background service is stopped. Start it on Home.'];
    }
    return <String>[
      for (final pc in state.pcs)
        if (state.outboxErrorOf(pc.id).isNotEmpty)
          state.outboxErrorOf(pc.id).contains(pc.name)
              ? state.outboxErrorOf(pc.id)
              : '${pc.name}: ${state.outboxErrorOf(pc.id)}',
    ];
  }

  Widget _empty(AppState state, _OutboxView view) {
    if (state.pcs.isEmpty) {
      return const EmptyState(
        icon: Icons.send_outlined,
        title: 'Pair a PC first',
        body: 'The messages your sessions ask you to send show up here once a PC is paired.',
      );
    }
    if (view.total > 0) {
      return EmptyState(
        icon: Icons.done_all_rounded,
        title: 'All sent',
        body: 'Nothing is left to send. The messages you marked as sent are kept: show them to copy one again, or to reply when somebody answers.',
        action: EmberButton(
          label: 'Show sent',
          icon: Icons.done_all_rounded,
          style: EmberButtonStyle.secondary,
          onPressed: _toggleSent,
        ),
      );
    }
    return EmptyState(
      icon: Icons.send_outlined,
      title: state.outboxKnown ? 'Nothing to send' : 'Asking the PCs…',
      body: state.outboxKnown
          ? 'When a session asks you to send someone a message, it is listed here by person.'
          : 'The list arrives as soon as a paired PC answers.',
    );
  }

  @override
  Widget build(BuildContext context) {
    final state = AppState.instance;
    return ListenableBuilder(
      listenable: state,
      builder: (context, _) {
        final t = Theme.of(context).textTheme;
        final view = _viewOf(state.outbox);
        final rows = view.rows(_person);
        final index = <String, int>{for (var i = 0; i < rows.length; i++) rows[i].key: i};
        final summary = _summary(view);
        final notes = _notes(state);
        return Scaffold(
          backgroundColor: Colors.transparent,
          body: RefreshIndicator(
            color: Ember.amber,
            backgroundColor: Ember.surface2,
            edgeOffset: MediaQuery.paddingOf(context).top + 8,
            onRefresh: state.refreshOutbox,
            child: CustomScrollView(
              physics: const AlwaysScrollableScrollPhysics(parent: BouncingScrollPhysics()),
              slivers: [
                SliverToBoxAdapter(
                  child: ScreenHeader(
                    title: 'To send',
                    subtitle: AnimatedSwitcher(
                      duration: Motion.base,
                      transitionBuilder: fadeUpTransition,
                      child: Text(summary, key: ValueKey<String>(summary)),
                    ),
                    actions: [
                      GhostIconButton(
                        icon: Icons.done_all_rounded,
                        tooltip: _showSent ? 'Hide sent' : 'Show sent',
                        color: _showSent ? Ember.amber : null,
                        onPressed: _showSent || view.total > view.unsent ? _toggleSent : null,
                      ),
                      GhostIconButton(
                        icon: Icons.refresh_rounded,
                        tooltip: 'Refresh',
                        onPressed: state.pcs.isEmpty ? null : state.refreshOutbox,
                      ),
                    ],
                  ),
                ),
                if (view.people.isNotEmpty)
                  SliverToBoxAdapter(
                    child: _PersonPills(
                      people: view.people,
                      unsent: view.unsent,
                      selected: _person,
                      onPick: _pick,
                    ),
                  ),
                if (rows.isEmpty)
                  SliverToBoxAdapter(child: _empty(state, view))
                else
                  SliverList.builder(
                    itemCount: rows.length,
                    // Rows keep their place in the tree when one above them
                    // leaves, so the cards below do not fade in again.
                    findChildIndexCallback: (key) => key is ValueKey<String> ? index[key.value] : null,
                    itemBuilder: (context, i) {
                      final row = rows[i];
                      final person = row.person;
                      if (person != null) {
                        return _PersonHeading(key: ValueKey<String>(row.key), person: person, first: i == 0);
                      }
                      final e = row.entry!;
                      return FadeSlideIn(
                        key: ValueKey<String>(row.key),
                        delay: Motion.stagger(i),
                        child: _MessageCard(
                          entry: e,
                          expanded: _expanded.contains(e.key),
                          onToggle: () => _toggleExpanded(e.key),
                          onMore: () => _showActions(e),
                          onCopy: () => _copy(e),
                          onOpen: (channel) => _open(channel, e),
                          onSent: (sent) => _setSent(e, sent),
                          onReply: () => _reply(e),
                        ),
                      );
                    },
                  ),
                if (notes.isNotEmpty)
                  SliverToBoxAdapter(
                    child: Padding(
                      padding: const EdgeInsets.fromLTRB(20, 6, 20, 0),
                      child: Text(
                        notes.join('\n'),
                        textAlign: rows.isEmpty ? TextAlign.center : TextAlign.start,
                        style: t.bodySmall?.copyWith(color: Ember.text3),
                      ),
                    ),
                  ),
                SliverPadding(padding: EdgeInsets.only(bottom: EmberTabBar.bottomInset(context))),
              ],
            ),
          ),
        );
      },
    );
  }
}

/// The row of pills under the header: everyone, then each person by name
/// with how many messages wait for them. Scrolls sideways.
class _PersonPills extends StatelessWidget {
  const _PersonPills({required this.people, required this.unsent, required this.selected, required this.onPick});

  final List<_Person> people;
  final int unsent;
  final String? selected;
  final ValueChanged<String?> onPick;

  @override
  Widget build(BuildContext context) {
    return SingleChildScrollView(
      scrollDirection: Axis.horizontal,
      physics: const BouncingScrollPhysics(),
      padding: const EdgeInsets.fromLTRB(16, 6, 16, 6),
      child: Row(
        children: [
          _FilterPill(label: 'All', count: unsent, selected: selected == null, onTap: () => onPick(null)),
          for (final p in people)
            Padding(
              key: ValueKey<String>(p.key),
              padding: const EdgeInsets.only(left: 8),
              child: _FilterPill(
                label: p.name,
                count: p.unsent,
                selected: selected == p.key,
                // Tapping the chosen person again shows everyone.
                onTap: () => onPick(selected == p.key ? null : p.key),
              ),
            ),
        ],
      ),
    );
  }
}

class _FilterPill extends StatelessWidget {
  const _FilterPill({required this.label, required this.count, required this.selected, required this.onTap});

  final String label;
  final int count;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    return Semantics(
      button: true,
      selected: selected,
      label: count > 0 ? '$label, $count to send' : label,
      excludeSemantics: true,
      onTap: onTap,
      child: PressScale(
        scale: 0.95,
        onTap: onTap,
        child: AnimatedContainer(
          duration: Motion.base,
          curve: Motion.easeOut,
          height: 36,
          padding: EdgeInsets.fromLTRB(14, 0, count > 0 ? 8 : 14, 0),
          decoration: BoxDecoration(
            gradient: selected ? Ember.fireSoft : null,
            color: selected ? null : Ember.surface.withValues(alpha: 0.8),
            borderRadius: BorderRadius.circular(999),
            border: Border.all(color: selected ? Ember.flame.withValues(alpha: 0.6) : Ember.line),
            boxShadow: selected ? [BoxShadow(color: Ember.flame.withValues(alpha: 0.3), blurRadius: 14)] : const [],
          ),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              ConstrainedBox(
                constraints: const BoxConstraints(maxWidth: 180),
                child: Text(
                  label,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: t.labelMedium?.copyWith(color: selected ? Ember.bg : Ember.text2, fontSize: 12.5),
                ),
              ),
              if (count > 0) ...[
                const SizedBox(width: 7),
                Container(
                  padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 1),
                  constraints: const BoxConstraints(minWidth: 20),
                  decoration: BoxDecoration(
                    color: selected ? Ember.bg.withValues(alpha: 0.22) : Ember.amber.withValues(alpha: 0.16),
                    borderRadius: BorderRadius.circular(999),
                  ),
                  child: Text(
                    '$count',
                    textAlign: TextAlign.center,
                    style: t.labelSmall?.copyWith(
                      color: selected ? Ember.bg : Ember.amber,
                      fontWeight: FontWeight.w700,
                    ),
                  ),
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }
}

/// A person's name above their messages, with how many are still to send.
class _PersonHeading extends StatelessWidget {
  const _PersonHeading({super.key, required this.person, required this.first});

  final _Person person;
  final bool first;

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    final count = person.unsent == 0 ? 'all sent' : '${person.unsent} to send';
    return Padding(
      padding: EdgeInsets.fromLTRB(22, first ? 10 : 16, 20, 10),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.baseline,
        textBaseline: TextBaseline.alphabetic,
        children: [
          Flexible(
            child: Text(
              person.name,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: t.titleSmall?.copyWith(fontSize: 15),
            ),
          ),
          const SizedBox(width: 8),
          Text(count, style: t.labelSmall?.copyWith(color: Ember.text3)),
        ],
      ),
    );
  }
}

/// One message: its channel, the text (a tap shows all of it), where it
/// came from, and what to do with it. A long press offers the rest.
class _MessageCard extends StatelessWidget {
  const _MessageCard({
    required this.entry,
    required this.expanded,
    required this.onToggle,
    required this.onMore,
    required this.onCopy,
    required this.onOpen,
    required this.onSent,
    required this.onReply,
  });

  final OutboxEntry entry;
  final bool expanded;
  final VoidCallback onToggle;
  final VoidCallback onMore;
  final VoidCallback onCopy;
  final ValueChanged<_Channel> onOpen;
  final ValueChanged<bool> onSent;
  final VoidCallback onReply;

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    final item = entry.item;
    final channel = _Channel.of(item.via);
    final direction = _directionOf(item.text);
    final style = DefaultTextStyle.of(context).style.merge(
          t.bodyMedium?.copyWith(color: item.sent ? Ember.text3 : Ember.text, height: 1.42),
        );
    final from = [
      if (item.sessionTitle.isNotEmpty) item.sessionTitle else if (item.project.isNotEmpty) item.project,
      entry.pcName,
      if (item.ts > 0) relativeTime(item.time),
    ].join(' · ');
    return GlassCard(
      margin: const EdgeInsets.fromLTRB(16, 0, 16, 10),
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 12),
      // A sent message steps back.
      fill: item.sent ? Ember.surface.withValues(alpha: 0.4) : null,
      onTap: onToggle,
      onLongPress: onMore,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (item.via.isNotEmpty || item.sent) ...[
            Row(
              children: [
                Expanded(
                  child: Align(
                    alignment: Alignment.centerLeft,
                    child: item.via.isEmpty
                        ? const SizedBox.shrink()
                        : _Pill(
                            icon: channel?.icon ?? Icons.alternate_email_rounded,
                            text: item.via,
                            color: channel?.color ?? Ember.text2,
                          ),
                  ),
                ),
                if (item.sent) ...[
                  const SizedBox(width: 8),
                  const Icon(Icons.check_circle_rounded, size: 13, color: Ember.ok),
                  const SizedBox(width: 4),
                  Flexible(
                    child: Text(
                      'Sent · ${relativeTime(item.sentTime)}',
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: t.labelSmall?.copyWith(color: Ember.ok),
                    ),
                  ),
                ],
              ],
            ),
            const SizedBox(height: 10),
          ],
          LayoutBuilder(
            builder: (context, box) {
              // Whether there is more than the card shows, measured the way
              // the text below is laid out.
              final painter = TextPainter(
                text: TextSpan(text: item.text, style: style),
                textDirection: direction,
                textScaler: MediaQuery.textScalerOf(context),
                maxLines: _collapsedLines,
              )..layout(maxWidth: box.maxWidth);
              final long = painter.didExceedMaxLines;
              painter.dispose();
              return Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  Text(
                    item.text,
                    style: style,
                    textDirection: direction,
                    textAlign: TextAlign.start,
                    maxLines: expanded ? null : _collapsedLines,
                    overflow: expanded ? null : TextOverflow.ellipsis,
                  ),
                  if (long)
                    Padding(
                      padding: const EdgeInsets.only(top: 6),
                      child: Text(
                        expanded ? 'Show less' : 'Show all',
                        style: t.labelSmall?.copyWith(color: Ember.amber),
                      ),
                    ),
                ],
              );
            },
          ),
          const SizedBox(height: 8),
          Text(
            from,
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: t.labelSmall?.copyWith(color: Ember.text3),
          ),
          const SizedBox(height: 12),
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              _ActionChip(icon: Icons.copy_rounded, label: 'Copy', onTap: onCopy),
              if (channel != null && !item.sent)
                _ActionChip(
                  icon: channel.icon,
                  label: 'Open ${channel.label}',
                  color: channel.color,
                  onTap: () => onOpen(channel),
                ),
              if (item.sent)
                _ActionChip(icon: Icons.undo_rounded, label: 'Undo', says: 'Mark not sent', onTap: () => onSent(false))
              else
                _ActionChip(
                  icon: Icons.check_rounded,
                  label: 'Sent',
                  says: 'Mark sent',
                  color: Ember.ok,
                  onTap: () => onSent(true),
                ),
              if (item.sessionId.isNotEmpty)
                _ActionChip(
                  icon: Icons.reply_rounded,
                  label: 'Reply',
                  says: 'Give the session what ${item.person} answered',
                  color: Ember.mewoSoft,
                  onTap: onReply,
                ),
            ],
          ),
        ],
      ),
    );
  }
}

/// The channel Claude named, as a small tinted pill.
class _Pill extends StatelessWidget {
  const _Pill({required this.icon, required this.text, required this.color});

  final IconData icon;
  final String text;
  final Color color;

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    return Container(
      padding: const EdgeInsets.fromLTRB(7, 2, 8, 2),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.14),
        borderRadius: BorderRadius.circular(999),
        border: Border.all(color: color.withValues(alpha: 0.4)),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: 11, color: color),
          const SizedBox(width: 4),
          Flexible(
            child: Text(
              text,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: t.labelSmall?.copyWith(color: color),
            ),
          ),
        ],
      ),
    );
  }
}

/// A small button on a message card. [says] is what a screen reader calls
/// it when the label alone would not tell.
class _ActionChip extends StatelessWidget {
  const _ActionChip({
    required this.icon,
    required this.label,
    required this.onTap,
    this.color = Ember.text2,
    this.says,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;
  final Color color;
  final String? says;

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    return Semantics(
      button: true,
      label: says ?? label,
      excludeSemantics: true,
      onTap: onTap,
      child: PressScale(
        scale: 0.94,
        onTap: onTap,
        child: Container(
          height: 36,
          padding: const EdgeInsets.symmetric(horizontal: 12),
          decoration: BoxDecoration(
            color: color.withValues(alpha: 0.13),
            borderRadius: BorderRadius.circular(999),
            border: Border.all(color: color.withValues(alpha: 0.4)),
          ),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(icon, size: 15, color: color),
              const SizedBox(width: 6),
              // Never wider than the card, however large the system text.
              Flexible(
                child: Text(
                  label,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: t.labelMedium?.copyWith(color: color, fontSize: 12.5),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

/// v4.9: where the user pastes what the person answered. Closes with what
/// to say once the session has it; stays open, with the text, when it does
/// not take it.
class OutboxReplySheet extends StatefulWidget {
  const OutboxReplySheet({super.key, required this.entry});

  final OutboxEntry entry;

  @override
  State<OutboxReplySheet> createState() => _OutboxReplySheetState();
}

class _OutboxReplySheetState extends State<OutboxReplySheet> {
  final AppState _state = AppState.instance;
  final TextEditingController _text = TextEditingController();
  String _busy = ''; // what is going on, '' when nothing is
  String _error = '';
  bool _closed = false; // the session has to be opened again first
  ScaffoldMessengerState? _messenger;

  /// The PC's reasons for refusing a message (sessions.rs).
  static const String _closedReason = 'Session is closed';
  static const String _asleepReason = 'This session is not listening';

  /// How long a session that is being opened again gets to listen.
  static const Duration _reopenWait = Duration(minutes: 2);

  OutboxItem get _item => widget.entry.item;
  String get _pcId => widget.entry.pcId;

  @override
  void initState() {
    super.initState();
    _text.addListener(() => setState(() {}));
  }

  @override
  void dispose() {
    _text.dispose();
    super.dispose();
  }

  /// Sends the text once: '' and whether it waits for Claude's turn, or why
  /// the PC refused it. A refused one leaves nothing in the session's chat.
  Future<(String, bool)> _sendOnce(String text) async {
    final m = await _state.sendMessage(_pcId, _item.sessionId, text);
    if (m == null) return ('Nothing to send', false);
    // The service gives every message a status: it waits up to a minute for
    // the PC to connect, then a moment for its answer.
    if (m.status == SendStatus.sending) {
      final settled = Completer<void>();
      void look() {
        if (m.status != SendStatus.sending && !settled.isCompleted) settled.complete();
      }

      _state.addListener(look);
      await settled.future.timeout(const Duration(seconds: 100), onTimeout: () {});
      _state.removeListener(look);
    }
    // The service's own "No answer from …" is no refusal either: the text
    // had left the phone. It stays in the chat, where a late answer lands.
    if (m.status == SendStatus.sending || m.reason.startsWith('No answer from')) {
      return ('No answer yet, so it is not certain that the reply arrived. Look at the session before you send it again.', false);
    }
    if (m.status == SendStatus.rejected) {
      // With the sheet gone, the chat keeps it, with its "Send again".
      if (mounted) _state.removeOutgoing(_pcId, _item.sessionId, m.clientId);
      return (m.reason.isEmpty ? 'The session did not take it' : m.reason, false);
    }
    return ('', m.status == SendStatus.queued);
  }

  static bool _notYet(String error) => error == _closedReason || error.startsWith(_asleepReason);

  Future<void> _send({bool reopen = false}) async {
    final text = outboxReplyText(_item, _text.text);
    if (text.isEmpty || _busy.isNotEmpty) return;
    HapticFeedback.lightImpact();
    // For the last word when the sheet is closed before it comes.
    _messenger = ScaffoldMessenger.of(context);
    setState(() {
      _busy = reopen
          ? 'Opening the session in VS Code on ${widget.entry.pcName}. This can take a minute. Closing this stops it.'
          : 'Sending…';
      _error = '';
    });
    if (reopen) {
      final error = await _state.openOnPc(_pcId, _item.sessionId);
      if (!mounted) return;
      // Without `closed`: a session of Claude Desktop is opened there by
      // hand, and the plain send has to be there then.
      if (error.isNotEmpty) return _refused(error);
    }
    var (error, queued) = await _sendOnce(text);
    if (reopen) {
      // Refused while it opens, and nothing is delivered then: asked again
      // until it listens, or until the sheet is closed.
      final until = DateTime.now().add(_reopenWait);
      while (mounted && _notYet(error) && DateTime.now().isBefore(until)) {
        await Future<void>.delayed(const Duration(seconds: 3));
        if (!mounted) return;
        (error, queued) = await _sendOnce(text);
      }
      if (_notYet(error)) {
        return _refused('The session did not open in time. Send this again once it is open in VS Code.', closed: true);
      }
    }
    if (error == _closedReason) return _refused('The session that wrote this message is closed.', closed: true);
    if (error.startsWith(_asleepReason)) {
      return _refused('The session is open but does not take messages yet. Write anything in it on the PC once, then send this again.');
    }
    if (error.isNotEmpty) return _refused(error);
    // Somebody who answered has the message: it is sent.
    final marks = !_item.sent;
    if (marks) unawaited(_state.setOutboxSent(_pcId, _item.id, true));
    final said = (queued ? 'Claude gets the reply after its current turn' : 'Claude has the reply') +
        (marks ? '. The message is marked as sent.' : '');
    if (!mounted) return _tell(said);
    // This sheet, not a screen a notification opened over it.
    final route = ModalRoute.of(context);
    final navigator = Navigator.of(context);
    if (route == null || route.isCurrent) {
      navigator.pop(said);
    } else if (route.isActive) {
      navigator.removeRoute(route, said);
    }
  }

  void _tell(String text) {
    final messenger = _messenger;
    if (messenger == null || !messenger.mounted) return;
    messenger
      ..clearSnackBars()
      ..showSnackBar(SnackBar(content: Text(text)));
  }

  void _refused(String error, {bool closed = false}) {
    if (!mounted) return _tell('The reply from ${_item.person}: $error');
    setState(() {
      _busy = '';
      _error = error;
      _closed = closed;
    });
  }

  @override
  Widget build(BuildContext context) {
    final t = Theme.of(context).textTheme;
    final ready = _busy.isEmpty && _text.text.trim().isNotEmpty;
    final title = _item.sessionTitle;
    return Padding(
      padding: EdgeInsets.only(bottom: MediaQuery.viewInsetsOf(context).bottom),
      child: SafeArea(
        child: SingleChildScrollView(
          padding: const EdgeInsets.fromLTRB(20, 0, 20, 16),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Text('What ${_item.person} answered', style: t.titleMedium),
              const SizedBox(height: 4),
              Text(
                'Goes to the session that wrote this message${title.isEmpty ? '' : ': $title'}.',
                style: t.bodySmall?.copyWith(color: Ember.text2),
              ),
              const SizedBox(height: 14),
              TextField(
                controller: _text,
                autofocus: true,
                minLines: 3,
                maxLines: 8,
                enabled: _busy.isEmpty,
                textDirection: _text.text.trim().isEmpty ? null : _directionOf(_text.text),
                textCapitalization: TextCapitalization.sentences,
                decoration: const InputDecoration(hintText: 'Paste or type the answer'),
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
                label: _closed ? 'Reopen and send' : 'Send to session',
                icon: _closed ? Icons.open_in_new_rounded : Icons.reply_rounded,
                expand: true,
                busy: _busy.isNotEmpty,
                onPressed: ready ? () => _send(reopen: _closed) : null,
              ),
              if (_busy.isNotEmpty)
                Padding(
                  padding: const EdgeInsets.only(top: 6),
                  child: Text(_busy, style: t.labelSmall?.copyWith(color: Ember.text3)),
                ),
            ],
          ),
        ),
      ),
    );
  }
}
