import 'dart:async';
import 'dart:io';
import 'package:flutter/material.dart';
import 'store.dart';

List<num> place(List main, List peer, String side) {
  final [num x, num y, num w, num h] = main;
  return switch (side) {
    'left' => [x - peer[2], y],
    'right' => [x + w, y],
    'above' => [x, y - peer[3]],
    'below' => [x, y + h],
    _ => throw ArgumentError(side)
  };
}

class SlateDevices extends StatefulWidget {
  const SlateDevices({super.key, required this.kvm});
  final Future<Config> Function(Config) kvm;
  @override
  State<SlateDevices> createState() => _SlateDevicesState();
}

class _SlateDevicesState extends State<SlateDevices> {
  Config? state;
  String error = '';
  bool busy = false;
  Timer? refresh;
  final code = TextEditingController();
  final address = TextEditingController();

  @override
  void dispose() {
    refresh?.cancel();
    code.dispose();
    address.dispose();
    super.dispose();
  }

  @override
  void initState() {
    super.initState();
    request();
    refresh = Timer.periodic(const Duration(seconds: 3), (_) {
      if (!busy && mounted && TickerMode.of(context)) request(null, true);
    });
  }

  Future<void> request([Config? command, bool silent = false]) async {
    if (busy) return;
    busy = true;
    if (!silent) setState(() => error = '');
    try {
      if (command != null) await widget.kvm(command);
      final response = await widget.kvm({'cmd': 'status'});
      if (mounted) {
        setState(() {
          state = response;
          if (command?['cmd'] == 'pair_code') code.clear();
        });
      }
    } catch (e) {
      if (mounted) {
        setState(() => error = e is SocketException
            ? 'Start the SlateLink KVM service to arrange PCs.'
            : e.toString());
      }
    } finally {
      busy = false;
      if (mounted && !silent) setState(() {});
    }
  }

  Widget toggle(String label, String cmd, bool value, [String? id]) =>
      SwitchListTile(
          contentPadding: EdgeInsets.zero,
          title: Text(label),
          value: value,
          onChanged: (on) =>
              request({'cmd': cmd, 'on': on, if (id != null) 'id': id}));
  @override
  Widget build(BuildContext context) {
    final devices = (state?['devices'] as List? ?? []).cast<Config>();
    final pairing = state?['pairing'] ?? {};
    final incoming = pairing['incoming'];
    final outgoing = pairing['outgoing'];
    final me = devices.where((d) => d['me'] == true).firstOrNull;
    return Card(
        margin: const EdgeInsets.only(bottom: 14),
        child: Padding(
            padding: const EdgeInsets.all(16),
            child: AbsorbPointer(
                absorbing: busy,
                child: Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      Row(children: [
                        Expanded(
                            child: Text('Computer layout & KVM',
                                style:
                                    Theme.of(context).textTheme.titleMedium)),
                        IconButton(
                            onPressed: () => request(),
                            tooltip: 'Refresh devices',
                            icon: const Icon(Icons.refresh))
                      ]),
                      if (error.isNotEmpty) Text(error),
                      if (me != null) ...[
                        Text(
                            'Edge capture • ${state?['capture'] ?? 'unknown'}'),
                        ScreenMap(devices),
                        Text(
                            'Relative to ${me['name']} • changes take effect immediately'),
                        toggle('Share mouse and keyboard', 'set_share',
                            state!['share_input']),
                        toggle('Accept input from paired PCs', 'set_accept',
                            state!['accept_input'] ?? true),
                        for (final peer
                            in devices.where((d) => d['me'] == false)) ...[
                          const Divider(),
                          toggle(
                              '${peer['name']} • ${peer['online'] == true ? 'online' : 'offline'}',
                              'set_peer_input',
                              peer['allow_input'] ?? true,
                              peer['id']),
                          Text(
                              'Position  ${peer['bbox'][0]}, ${peer['bbox'][1]}'),
                          Wrap(children: [
                            for (final side in [
                              'left',
                              'above',
                              'below',
                              'right'
                            ])
                              TextButton(
                                  onPressed: () => request({
                                        'cmd': 'set_positions',
                                        'positions': {
                                          peer['id']: place(
                                              me['bbox'], peer['bbox'], side)
                                        }
                                      }),
                                  child: Text(side))
                          ]),
                        ],
                      ],
                      if (state != null) ...[
                        const Divider(),
                        Text('Pair another computer',
                            style: Theme.of(context).textTheme.titleSmall),
                        const SizedBox(height: 8),
                        const Text(
                            'For shared mouse, keyboard and clipboard. Use the Connection page for RustDesk sessions.'),
                        const SizedBox(height: 12),
                        if (incoming != null)
                          SelectableText(
                              "Enter ${incoming['code']} on ${incoming['name']}",
                              style: Theme.of(context).textTheme.titleLarge),
                        if ((pairing['message'] ?? '').isNotEmpty)
                          Text(pairing['message']),
                        if (outgoing?['state'] == 'enter_code')
                          TextField(
                              controller: code,
                              keyboardType: TextInputType.number,
                              decoration: InputDecoration(
                                  labelText: 'Code shown on the other PC',
                                  suffixIcon: IconButton(
                                      icon: const Icon(Icons.check),
                                      tooltip: 'Confirm pairing',
                                      onPressed: () => request({
                                            'cmd': 'pair_code',
                                            'code': code.text.trim()
                                          })))),
                        if (incoming != null || outgoing != null)
                          TextButton(
                              onPressed: () => request({'cmd': 'pair_cancel'}),
                              child: const Text('Cancel pairing'))
                        else ...[
                          for (final pc in state?['discovered'] ?? [])
                            ListTile(
                                contentPadding: EdgeInsets.zero,
                                title: Text(pc['name']),
                                trailing: OutlinedButton(
                                    onPressed: () => request(
                                        {'cmd': 'pair', 'id': pc['id']}),
                                    child: const Text('Pair'))),
                          TextField(
                              controller: address,
                              decoration: InputDecoration(
                                  labelText: 'Pair by IP address',
                                  suffixIcon: IconButton(
                                      icon: const Icon(Icons.add_link),
                                      tooltip: 'Pair by address',
                                      onPressed: () => request({
                                            'cmd': 'pair',
                                            'addr': address.text.trim()
                                          })))),
                        ]
                      ],
                      TextButton(
                          onPressed: () async {
                            try {
                              await Process.start(
                                  '${Platform.environment['HOME']}/.local/opt/rustdesk-slatelink/current/slatelink-gui',
                                  [],
                                  mode: ProcessStartMode.detached);
                            } catch (e) {
                              if (mounted) {
                                setState(() => error =
                                    'Install the SlateLink panel for advanced pairing and layout.');
                              }
                            }
                          },
                          child: const Text(
                              'Open advanced panel for pairing and drag layout')),
                    ]))));
  }
}

/// The daemon reports absolute logical pixels, including negative origins.
class ScreenMap extends StatelessWidget {
  const ScreenMap(this.devices, {super.key});
  final List<Config> devices;
  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    Rect box(Config device) {
      final b = (device['bbox'] as List).cast<num>();
      return Rect.fromLTWH(
          b[0].toDouble(), b[1].toDouble(), b[2].toDouble(), b[3].toDouble());
    }

    final bounds = devices.map(box).reduce((a, b) => a.expandToInclude(b));
    if (bounds.isEmpty) return const SizedBox.shrink();
    return Container(
        height: 176,
        margin: const EdgeInsets.symmetric(vertical: 12),
        padding: const EdgeInsets.all(12),
        decoration: BoxDecoration(
            color: colors.onSurface.withOpacity(.045),
            borderRadius: BorderRadius.circular(12)),
        child: LayoutBuilder(builder: (context, size) {
          final scale = applyBoxFit(BoxFit.contain, bounds.size, size.biggest)
                  .destination
                  .width /
              bounds.width;
          return Center(
              child: SizedBox(
                  width: bounds.width * scale,
                  height: bounds.height * scale,
                  child: Stack(children: [
                    for (final d in devices)
                      Positioned.fromRect(
                          rect: MatrixUtils.transformRect(
                              Matrix4.diagonal3Values(scale, scale, 1),
                              box(d).shift(-bounds.topLeft)),
                          child: DecoratedBox(
                              decoration: BoxDecoration(
                                  color: d['me'] == true
                                      ? colors.primary
                                      : colors.secondaryContainer,
                                  borderRadius: BorderRadius.circular(6)),
                              child: Center(
                                  child: FittedBox(
                                      fit: BoxFit.scaleDown,
                                      child: Padding(
                                        padding: const EdgeInsets.all(8),
                                        child: Text(d['name'],
                                            style: TextStyle(
                                                fontWeight: FontWeight.w600,
                                                color: d['me'] == true
                                                    ? colors.onPrimary
                                                    : colors
                                                        .onSecondaryContainer)),
                                      ))))),
                  ])));
        }));
  }
}
