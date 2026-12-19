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
  @override
  void initState() {
    super.initState();
    request();
  }

  Future<void> request([Config? command]) async {
    if (busy) return;
    setState(() {
      busy = true;
      error = '';
    });
    try {
      if (command != null) await widget.kvm(command);
      final response = await widget.kvm({'cmd': 'status'});
      if (mounted) setState(() => state = response);
    } catch (e) {
      if (mounted) {
        setState(() => error = e is SocketException
            ? 'Start the SlateLink KVM service to arrange PCs.'
            : e.toString());
      }
    } finally {
      if (mounted) setState(() => busy = false);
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
                      TextButton(
                          onPressed: () async {
                            try {
                              await Process.start(
                                  '${Platform.environment['HOME']}/.local/bin/slatelink-gui',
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
