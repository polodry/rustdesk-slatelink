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
      await open(result, 'auto');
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

  Future<void> open(Config pc, String mode) async {
    final id = (pc['rustdesk_id'] ?? '').toString().replaceAll(' ', '');
    SlateStore.nextAuto = null;
    if (mode == 'performance') {
      final state =
          await SlateStore.channel.invokeMethod<String>('prepare', pc);
      if (!mounted) return;
      if (state != 'ready' && id.isNotEmpty) {
        // Keep a usable desktop even if the agent is missing or locked.
        SlateStore.nextAuto = {...pc, 'engine': 'auto'};
        Navigator.pop(context);
        widget.connect(id);
        return;
      }
      if (state != 'ready') {
        status = switch (state) {
          'locked' => 'PC locked. Use RustDesk to sign in.',
          'unpaired' =>
            'Add the RustDesk ID to pair automatically or choose Pair via USB.',
          _ =>
            'Could not verify the SlateLink agent. Check the address and transport or use RustDesk.'
        };
        return;
      }
      await SlateSettings.launch(context);
      return;
    }
    if (mode == 'auto') SlateStore.nextAuto = {...pc, 'engine': 'auto'};
    if (mounted) {
      Navigator.pop(context);
      widget.connect(id);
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
              Wrap(spacing: 8, runSpacing: 8, children: [
                if (id.isNotEmpty)
                  FilledButton(
                      onPressed: () => run(() => open(pc, 'auto')),
                      child: const Text('Auto • RustDesk sign-in')),
                if (id.isNotEmpty)
                  OutlinedButton(
                      onPressed: () => run(() => open(pc, 'standard')),
                      child: const Text('RustDesk • Compatibility')),
                if (host.isNotEmpty)
                  FilledButton.icon(
                      onPressed: () => run(() => open(pc, 'performance')),
                      icon: const Icon(Icons.bolt),
                      label: const Text('SlateLink • Performance')),
              ])
            ])));
  }
}
