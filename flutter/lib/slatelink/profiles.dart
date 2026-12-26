import 'dart:convert';
import 'package:flutter/material.dart';
import 'store.dart';
import 'settings.dart';

List<Config> savedPCs(Config prefs) {
  if (prefs['profiles'] != null) {
    return (jsonDecode(prefs['profiles']) as List).cast<Config>().toList();
  }
  if ((prefs['pc_name'] ?? '').isEmpty &&
      (prefs['rustdesk_id'] ?? '').isEmpty) {
    return [];
  }
  return [
    {
      for (final key in ['pc_name', 'host_ip', 'rustdesk_id', 'use_usb'])
        key: prefs[key]
    }
  ];
}

class StreamDevices extends StatefulWidget {
  const StreamDevices({super.key, required this.connect, this.initialId = ''});
  final void Function(String) connect;
  final String initialId;
  @override
  State<StreamDevices> createState() => _StreamDevicesState();
}

class _StreamDevicesState extends State<StreamDevices> {
  List<Config> pcs = [];
  bool busy = false;
  String status = '';
  @override
  void initState() {
    super.initState();
    run(() async {
      pcs = savedPCs(await SlateStore.read());
    });
  }

  Future<void> run(Future<void> Function() fn) async {
    if (busy) return;
    setState(() {
      busy = true;
      status = '';
    });
    try {
      await fn();
    } catch (e) {
      status = 'Could not complete this action. $e';
    } finally {
      if (mounted) setState(() => busy = false);
    }
  }

  Future<void> save(List<Config> next) async {
    await SlateStore.save({'profiles': jsonEncode(next)});
    pcs = next;
  }

  Future<void> edit([Config? old, String? paired]) async {
    final name = TextEditingController(text: paired ?? old?['pc_name'] ?? '');
    final id =
        TextEditingController(text: old?['rustdesk_id'] ?? widget.initialId);
    final ip = TextEditingController(text: old?['host_ip'] ?? '');
    bool usb = old?['use_usb'] ?? false;
    final form = GlobalKey<FormState>();
    final result = await showDialog<Config>(
        context: context,
        builder: (ctx) => StatefulBuilder(
            builder: (ctx, update) => AlertDialog(
                    title: Text(paired != null
                        ? 'Paired with $paired'
                        : old == null
                            ? 'Pair with RustDesk'
                            : 'Edit device'),
                    content: SingleChildScrollView(
                        child: Form(
                            key: form,
                            child: Column(
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  TextFormField(
                                      controller: id,
                                      decoration: const InputDecoration(
                                          labelText: 'RustDesk ID',
                                          helperText:
                                              'Use the ID shown on the PC'),
                                      validator: (v) => v!.trim().isEmpty &&
                                              name.text.trim().isEmpty
                                          ? 'Enter an ID or a paired hostname'
                                          : null),
                                  TextFormField(
                                      controller: name,
                                      readOnly: paired != null,
                                      decoration: const InputDecoration(
                                          labelText: 'SlateLink hostname',
                                          helperText:
                                              'Auto can use the RustDesk hostname')),
                                  SwitchListTile(
                                      contentPadding: EdgeInsets.zero,
                                      title:
                                          const Text('Use USB for SlateLink'),
                                      value: usb,
                                      onChanged: (v) => update(() => usb = v)),
                                  if (!usb)
                                    TextFormField(
                                        controller: ip,
                                        decoration: const InputDecoration(
                                            labelText: 'Wi-Fi IP address',
                                            helperText:
                                                'Blank uses local discovery')),
                                ]))),
                    actions: [
                      TextButton(
                          onPressed: () => Navigator.pop(ctx),
                          child: const Text('Cancel')),
                      FilledButton(
                          onPressed: () {
                            if (form.currentState!.validate()) {
                              Navigator.pop(ctx, <String, dynamic>{
                                'pc_name': name.text.trim(),
                                'rustdesk_id': id.text.replaceAll(' ', ''),
                                'host_ip': ip.text.trim(),
                                'use_usb': usb
                              });
                            }
                          },
                          child: Text(old == null && paired == null && !usb
                              ? 'Save and connect'
                              : 'Save'))
                    ])));
    if (result == null || !mounted) return;
    final next = [...pcs];
    final i = old == null ? -1 : next.indexOf(old);
    if (i < 0) {
      next.add(result);
    } else {
      next[i] = result;
    }
    await save(next);
    if (mounted &&
        old == null &&
        paired == null &&
        result['rustdesk_id'] != '' &&
        result['use_usb'] != true) {
      SlateStore.nextAuto = {...result, 'engine': 'auto'};
      Navigator.pop(context);
      widget.connect(result['rustdesk_id']);
    }
  }

  Future<void> pair() async {
    final host = await SlateStore.channel.invokeMethod<String>('pairUsb');
    if (host == null) {
      status =
          'No USB agent found. Connect the PC by USB, authorize ADB and start the SlateLink agent.';
      return;
    }
    if (mounted) {
      await edit(pcs.where((p) => p['pc_name'] == host).firstOrNull, host);
    }
  }

  Future<void> remove(Config pc) async {
    final ok = await showDialog<bool>(
        context: context,
        builder: (ctx) => AlertDialog(
                title: const Text('Forget device?'),
                content: const Text(
                    'Remove this shortcut and its local SlateLink key. RustDesk history stays available.'),
                actions: [
                  TextButton(
                      onPressed: () => Navigator.pop(ctx),
                      child: const Text('Cancel')),
                  FilledButton(
                      onPressed: () => Navigator.pop(ctx, true),
                      child: const Text('Forget'))
                ]));
    if (ok != true) return;
    final next = [...pcs]..remove(pc);
    final id = pc['rustdesk_id'] ?? '';
    if (id.isNotEmpty && !next.any((p) => p['rustdesk_id'] == id)) {
      await SlateStore.channel.invokeMethod<void>('forgetRustDesk', id);
    }
    if ((pc['pc_name'] ?? '').isNotEmpty &&
        !next.any((p) => p['pc_name'] == pc['pc_name'])) {
      await SlateStore.channel.invokeMethod<void>('forget', pc['pc_name']);
    }
    await save(next);
  }

  @override
  Widget build(BuildContext context) => Scaffold(
      appBar: AppBar(title: const Text('Devices & streams')),
      body: SafeArea(
          child: Center(
              child: ConstrainedBox(
                  constraints: const BoxConstraints(maxWidth: 680),
                  child: AbsorbPointer(
                      absorbing: busy,
                      child: ListView(
                          padding: const EdgeInsets.all(16),
                          children: [
                            Wrap(spacing: 12, runSpacing: 8, children: [
                              FilledButton.icon(
                                  onPressed: () => run(() => edit()),
                                  icon: const Icon(Icons.add),
                                  label: const Text('Pair with RustDesk')),
                              OutlinedButton.icon(
                                  onPressed: () => run(pair),
                                  icon: const Icon(Icons.usb),
                                  label: const Text('Pair via USB')),
                            ]),
                            if (busy) const LinearProgressIndicator(),
                            if (status.isNotEmpty)
                              Padding(
                                  padding:
                                      const EdgeInsets.symmetric(vertical: 12),
                                  child: Text(status,
                                      style: TextStyle(
                                          color: Theme.of(context)
                                              .colorScheme
                                              .error))),
                            const Padding(
                                padding: EdgeInsets.symmetric(vertical: 16),
                                child: Text(
                                    'Sign in once with your RustDesk ID and password. Auto uses encrypted RustDesk file transfer to pair SlateLink on a supported PC. USB pairing is optional.')),
                            for (final pc in pcs) card(pc),
                            if (pcs.isEmpty)
                              const ListTile(
                                  leading: Icon(Icons.devices),
                                  title: Text('No saved devices'),
                                  subtitle: Text(
                                      'Add a RustDesk ID or connect a SlateLink PC by USB.')),
                          ]))))));
  Widget card(Config pc) {
    final host = pc['pc_name'] ?? '', id = pc['rustdesk_id'] ?? '';
    return Card(
        child: Padding(
            padding: const EdgeInsets.all(14),
            child:
                Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              Row(children: [
                const Icon(Icons.computer),
                const SizedBox(width: 12),
                Expanded(
                    child: Text(host.isEmpty ? id : host,
                        style: Theme.of(context).textTheme.titleMedium)),
                IconButton(
                    tooltip: 'Edit',
                    onPressed: () => run(() => edit(pc)),
                    icon: const Icon(Icons.edit_outlined)),
                IconButton(
                    tooltip: 'Forget',
                    onPressed: () => run(() => remove(pc)),
                    icon: const Icon(Icons.delete_outline))
              ]),
              if (host.isNotEmpty)
                Text([
                  if (id.isNotEmpty) id,
                  pc['use_usb'] == true ? 'USB' : 'Wi-Fi'
                ].join(' • ')),
              const SizedBox(height: 12),
              StreamActions(
                  pc: pc,
                  key: ObjectKey(pc),
                  connect: (target) {
                    Navigator.pop(context);
                    widget.connect(target);
                  })
            ])));
  }
}

class StreamActions extends StatefulWidget {
  const StreamActions(
      {super.key, required this.pc, required this.connect, this.header});
  final Widget? header;
  final Config pc;
  final ValueChanged<String> connect;
  @override
  State<StreamActions> createState() => _StreamActionsState();
}

class _StreamActionsState extends State<StreamActions> {
  static bool opening = false;
  bool busy = false;

  String selected = 'auto';
  String get identity => jsonEncode([
        widget.pc['rustdesk_id'],
        widget.pc['pc_name']?.toString().toLowerCase()
      ]);

  Future<Config> preferences() async {
    try {
      return await SlateStore.channel
              .invokeMapMethod<String, dynamic>('read') ??
          {};
    } catch (_) {
      return {};
    }
  }

  Config choices(Config prefs) {
    try {
      return jsonDecode(prefs['stream_modes'] ?? '{}') as Config;
    } catch (_) {
      return {};
    }
  }

  @override
  void initState() {
    super.initState();
    preferences().then((prefs) {
      if (!mounted || busy) return;
      final saved = choices(prefs)[identity];
      if (const ['standard', 'performance', 'auto'].contains(saved)) {
        setState(() => selected = saved);
      }
    });
  }

  Future<void> open(String? requested) async {
    if (opening) return;
    opening = true;
    setState(() => busy = true);
    var pc = widget.pc;
    final id = (pc['rustdesk_id'] ?? '').toString().replaceAll(' ', '');
    bool current() =>
        mounted &&
        widget.pc['rustdesk_id'] == pc['rustdesk_id'] &&
        widget.pc['pc_name'] == pc['pc_name'];
    try {
      SlateStore.nextAuto = null;
      final prefs = await preferences();
      if (!current()) return;
      final modes = choices(prefs);
      final saved = modes[identity];
      String mode = requested ??
          (const ['standard', 'performance', 'auto'].contains(saved)
              ? saved as String
              : selected);
      modes[identity] = mode;
      try {
        await SlateStore.channel
            .invokeMethod<void>('save', {'stream_modes': jsonEncode(modes)});
      } catch (_) {
        // An unavailable preference store must not prevent a RustDesk connection.
      }
      if (!current()) return;
      selected = mode;
      if (mode != 'standard' && id.isNotEmpty && prefs['profiles'] is String) {
        try {
          final profile = savedPCs(prefs)
              .where((p) =>
                  p['rustdesk_id'] == id &&
                  p['pc_name']?.toString().toLowerCase() ==
                      pc['pc_name']?.toString().toLowerCase())
              .firstOrNull;
          pc = {...?profile, ...pc};
        } on FormatException {
          // Allow the user to connect even if an older profile is malformed.
        }
      }
      if (mode == 'auto' &&
          (pc['pc_name'] ?? '').isNotEmpty &&
          pc['use_usb'] != true) {
        // Android Auto accepts only a grant bound to this RustDesk ID and hostname.
        String? state;
        try {
          state = await SlateStore.channel
              .invokeMethod<String>('prepare', {...pc, 'engine': 'auto'});
        } catch (_) {
          // RustDesk can still reach a peer when local discovery is unavailable.
        }
        if (!current()) return;
        if (state == 'ready') {
          final ended = await SlateSettings.launch(context, fallback: true);
          if (!current() || ended) return;
          mode = 'standard';
        }
      }
      if (mode == 'performance') {
        String? state;
        try {
          state = await SlateStore.channel
              .invokeMethod<String>('prepare', {...pc, 'engine': mode});
        } catch (_) {
          state = 'offline';
        }
        if (!current()) return;
        if (state == 'ready') {
          await SlateSettings.launch(context);
          return;
        }
        final pair = state == 'unpaired' && pc['use_usb'] != true;
        final reason = switch (state) {
          'locked' => 'This PC is locked. Use RustDesk to sign in.',
          'busy' => 'Another SlateLink session is running.',
          'unpaired' => pair && id.isNotEmpty
              ? 'Sign in with RustDesk to pair SlateLink.'
              : 'Check USB pairing and the SlateLink agent.',
          _ => 'Check the network and the SlateLink agent on this PC.'
        };
        final agreed = await showDialog<bool>(
            context: context,
            builder: (ctx) => AlertDialog(
                    title: const Text('SlateLink unavailable'),
                    content: Text(reason),
                    actions: [
                      TextButton(
                          onPressed: () => Navigator.pop(ctx, false),
                          child: const Text('Cancel')),
                      if (id.isNotEmpty && state != 'busy')
                        FilledButton(
                            onPressed: () => Navigator.pop(ctx, true),
                            child: Text(
                                pair ? 'Pair with RustDesk' : 'Use RustDesk'))
                    ]));
        if (!current() || agreed != true) return;
        mode = pair ? 'auto' : 'standard';
      }
      if (mode == 'auto') SlateStore.nextAuto = {...pc, 'engine': 'auto'};
      widget.connect(id);
    } finally {
      opening = false;
      if (mounted) setState(() => busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final hasId = (widget.pc['rustdesk_id'] ?? '').isNotEmpty;
    final buttons = Row(children: [
      for (final entry in {
        if (hasId) 'auto': 'Auto',
        if (hasId) 'standard': 'RustDesk',
        'performance': 'SlateLink'
      }.entries)
        Expanded(child: Builder(builder: (context) {
          final action = busy ? null : () => open(entry.key);
          final label = FittedBox(child: Text(entry.value));
          const padding = EdgeInsets.symmetric(horizontal: 2);
          return selected == entry.key || !hasId
              ? FilledButton(
                  style: FilledButton.styleFrom(padding: padding),
                  onPressed: action,
                  child: label)
              : TextButton(
                  style: TextButton.styleFrom(padding: padding),
                  onPressed: action,
                  child: label);
        }))
    ]);
    if (widget.header == null) return buttons;
    return Column(mainAxisSize: MainAxisSize.min, children: [
      GestureDetector(
        behavior: HitTestBehavior.opaque,
        onTap: busy ? null : () => open(null),
        child: widget.header,
      ),
      const SizedBox(height: 4),
      Padding(
          padding: const EdgeInsets.symmetric(horizontal: 8), child: buttons),
    ]);
  }
}
