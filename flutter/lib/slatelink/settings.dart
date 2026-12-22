import 'dart:io';
import 'package:flutter/material.dart';
import 'package:url_launcher/url_launcher.dart';
import 'store.dart';
import 'devices.dart';

class SlateSettings extends StatefulWidget {
  const SlateSettings(
      {super.key,
      this.read = SlateStore.read,
      this.kvm = SlateStore.kvm,
      this.onDevices});
  final VoidCallback? onDevices;
  final Future<Config> Function() read;
  final Future<Config> Function(Config) kvm;
  static bool _running = false;
  static Future<bool> launch(BuildContext context,
      {bool fallback = false}) async {
    if (_running) return true;
    _running = true;
    try {
      final switchBack =
          await SlateStore.channel.invokeMethod<bool>('start', fallback);
      return switchBack != true;
    } catch (e) {
      if (context.mounted) {
        ScaffoldMessenger.of(context)
            .showSnackBar(SnackBar(content: Text('SlateLink: $e')));
      }
      return !fallback;
    } finally {
      _running = false;
    }
  }

  @override
  State<SlateSettings> createState() => _SlateSettingsState();
}

class _SlateSettingsState extends State<SlateSettings> {
  final form = GlobalKey<FormState>();
  Config data = {}, changes = {};
  bool ready = false, saving = false;
  String message = '';
  int revision = 0, resolutionRevision = 0;
  @override
  void initState() {
    super.initState();
    load();
  }

  Future<void> load() async {
    try {
      final values = await widget.read();
      if (!mounted) return;
      setState(() {
        data = {...values};
        changes = {};
        revision++;
        ready = true;
        message = '';
      });
    } catch (e) {
      if (mounted) setState(() => message = 'Could not read settings. $e');
    }
  }

  Future<void> save() async {
    if (!form.currentState!.validate()) return;
    if (changes.containsKey('width') || changes.containsKey('height')) {
      changes['aspect_preset'] =
          8; // Preserve explicit dimensions when the advanced panel opens.
    }
    setState(() => saving = true);
    try {
      await SlateStore.save(changes);
      if (mounted) {
        setState(() {
          changes = {};
          message = Platform.isAndroid
              ? 'Saved'
              : 'Saved for the next SlateLink session';
        });
      }
    } catch (e) {
      if (mounted) setState(() => message = 'Could not save. $e');
    } finally {
      if (mounted) setState(() => saving = false);
    }
  }

  void edit(String key, dynamic value) => setState(() {
        data[key] = changes[key] = value;
        message = '';
      });
  Widget group(String title, IconData icon, List<Widget> children) => Card(
      margin: const EdgeInsets.only(bottom: 14),
      child: Padding(
          padding: const EdgeInsets.all(16),
          child:
              Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
            Row(children: [
              Icon(icon, color: Theme.of(context).colorScheme.primary),
              const SizedBox(width: 10),
              Expanded(
                  child: Text(title,
                      style: Theme.of(context).textTheme.titleMedium))
            ]),
            const SizedBox(height: 16),
            ...children
          ])));
  Widget toggle(String key, String label, [bool initial = true]) =>
      SwitchListTile(
          contentPadding: EdgeInsets.zero,
          title: Text(label),
          value: data[key] ?? initial,
          onChanged: (v) => edit(key, v));
  static const controlDecoration = InputDecoration(
    isDense: true,
    border: OutlineInputBorder(),
    contentPadding: EdgeInsets.symmetric(horizontal: 12, vertical: 12),
  );
  Widget labeled(String label, Widget control) => Padding(
        padding: const EdgeInsets.only(bottom: 16),
        child:
            Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
          Text(label, style: Theme.of(context).textTheme.titleSmall),
          const SizedBox(height: 6),
          Semantics(label: label, child: control),
        ]),
      );

  Widget choice(String key, String label, Map<dynamic, String> options) {
    final v = data[key] ?? options.keys.first;
    return labeled(
        label,
        DropdownButtonFormField<dynamic>(
            isExpanded: true,
            value: options.containsKey(v) ? v : options.keys.first,
            decoration: controlDecoration,
            items: options.entries
                .map((e) => DropdownMenuItem(
                    value: e.key,
                    child: Text(e.value,
                        maxLines: 1, overflow: TextOverflow.ellipsis)))
                .toList(),
            onChanged: (v) => edit(key, v)));
  }

  Widget field(String key, String label, [String initial = '']) => labeled(
      label,
      TextFormField(
          key: ValueKey(key),
          initialValue: data[key] ?? initial,
          decoration: controlDecoration,
          onChanged: (v) => edit(key, v.trim())));
  Widget number(String key, String label, num initial, num min, num max) {
    num? parse(String s) =>
        initial is int ? int.tryParse(s) : double.tryParse(s);
    return labeled(
        label,
        TextFormField(
            key: ValueKey(key),
            initialValue: (data[key] ?? initial).toString(),
            keyboardType:
                TextInputType.numberWithOptions(decimal: initial is double),
            decoration: controlDecoration,
            validator: (s) {
              final v = parse(s ?? '');
              return v != null && v.isFinite && v >= min && v <= max
                  ? null
                  : 'Enter $min – $max';
            },
            onChanged: (s) {
              final v = parse(s);
              if (v != null) edit(key, v);
            }));
  }

  List<Widget> desktop() => [
        group('Display & placement', Icons.desktop_windows, [
          choice('mode', 'Display mode', {
            'mirror_direct': 'Mirror',
            'extend': 'Extend desktop',
            'pen_only': 'Input only'
          }),
          choice('position', 'Tablet position', {
            'right': 'Right of main display',
            'left': 'Left of main display',
            'above': 'Above',
            'below': 'Below',
            'auto': 'Automatic'
          }),
          field('source_mon', 'Source monitor (blank for primary)'),
          number('scale', 'Virtual display scale', 1.0, 0.5, 3),
          Text('Resolution presets',
              style: Theme.of(context).textTheme.titleSmall),
          const SizedBox(height: 4),
          Wrap(spacing: 8, runSpacing: 4, children: [
            for (final preset in const [
              (2560, 1600),
              (1920, 1200),
              (1280, 800),
              (2560, 1440),
              (1920, 1080),
              (2160, 1440),
              (1600, 1200)
            ])
              ActionChip(
                  label: Text('${preset.$1} × ${preset.$2}'),
                  onPressed: () {
                    edit('width', preset.$1);
                    edit('height', preset.$2);
                    setState(() => resolutionRevision++);
                  }),
          ]),
          const SizedBox(height: 12),
          Row(key: ValueKey(resolutionRevision), children: [
            Expanded(child: number('width', 'Width', 2560, 640, 4096)),
            const SizedBox(width: 16),
            Expanded(child: number('height', 'Height', 1600, 480, 2560))
          ]),
          choice(
              'fps', 'Refresh rate', {90: '90 Hz', 60: '60 Hz', 120: '120 Hz'}),
          toggle('aspect_borders', 'Preserve aspect ratio'),
        ]),
        SlateDevices(kvm: widget.kvm),
        if (Platform.isLinux) const TrustedDevices(),
        group('Streaming', Icons.speed, [
          choice('transport', 'Connection', {'usb': 'USB-C', 'wifi': 'Wi-Fi'}),
          field('tablet_ip', 'Tablet IP address'),
          choice('encoder', 'HEVC encoder', {
            'auto': 'Automatic',
            'vaapi': 'VA-API • Intel / AMD',
            'nvenc': 'NVIDIA NVENC'
          }),
          number('bitrate_mbps', 'Bitrate (Mbps)', 32, 8, 80),
          toggle('audio', 'Stream computer audio'),
          toggle('mic', 'Allow tablet microphone'),
        ]),
        group('S Pen', Icons.edit_outlined, [
          field('pen_target', 'Map to monitor • auto, all, or output name',
              'auto'),
          choice('pen_mode', 'Pen mode', {
            'auto': 'Automatic',
            'tablet': 'Drawing tablet',
            'mouse': 'Mouse'
          }),
          field('tablet_apps', 'Drawing apps'),
          choice('pressure_preset', 'Pressure curve', {
            'linear': 'Linear',
            'soft': 'Soft',
            'firm': 'Firm',
            's-curve': 'S-curve',
            'custom': 'Custom gamma'
          }),
          number('gamma', 'Pressure gamma', 1.0, 0.35, 2.5),
          number('tilt_scale', 'Tilt scale', 1.0, 0.25, 2.5),
          toggle('invert_tilt_x', 'Invert horizontal tilt', false),
          toggle('invert_tilt_y', 'Invert vertical tilt', false),
          choice('pen_button', 'Side button', {
            'stylus': 'Stylus button',
            'key': 'Keyboard shortcut',
            'eraser': 'Eraser',
            'disabled': 'Disabled'
          }),
          choice('pen_button_mode', 'Shortcut action',
              {'tap': 'Tap', 'hold': 'Hold'}),
          field('pen_button_key', 'Shortcut on press'),
          field('pen_button_release_key', 'Shortcut on release'),
        ]),
        group('Forward input', Icons.keyboard, [
          toggle('forward_touch', 'Touch'),
          toggle('forward_keyboard', 'Keyboard'),
          toggle('forward_mouse', 'Mouse'),
          toggle('forward_gamepad', 'Gamepad'),
        ]),
      ];
  List<Widget> android() => [
        group('Connection', Icons.bolt, [
          FilledButton.icon(
            icon: const Icon(Icons.devices),
            label: const Text('USB pairing & saved addresses'),
            onPressed: saving
                ? null
                : () async {
                    if (changes.isNotEmpty) await save();
                    if (mounted && changes.isEmpty) widget.onDevices?.call();
                  },
          ),
          const Padding(
              padding: EdgeInsets.symmetric(vertical: 12),
              child: Text(
                  'Choose RustDesk or SlateLink on the home screen. USB pairing is optional.')),
          toggle('direct_mode', 'Wi-Fi Direct', false),
        ]),
        group('Display & audio', Icons.tablet, [
          choice('pc_mode', 'Display mode', {
            'pc': 'Use PC settings',
            'mirror': 'Mirror',
            'extend': 'Extend desktop',
            'pen_only': 'Input only'
          }),
          toggle('aspect_fit', 'Fit to screen'),
          toggle('game_mode', 'Game mode • 1280 × 800', false),
          toggle('audio_enabled', 'Play computer audio'),
          toggle('mic_enabled', 'Send microphone', false),
        ]),
        group('Input & sharing', Icons.touch_app, [
          OutlinedButton.icon(
              icon: const Icon(Icons.touch_app),
              label: const Text('Restore touch, keyboard and mouse'),
              onPressed: () async {
                for (final key in [
                  'touch_enabled',
                  'touchpad_mode',
                  'forward_input'
                ]) {
                  edit(key, true);
                }
                await save();
              }),
          toggle('forward_input', 'Forward keyboard and mouse'),
          toggle('touch_enabled', 'Touch'),
          toggle('touchpad_mode',
              'Use touch as a trackpad • off for direct touch'),
          toggle('palm_rejection', 'Palm rejection'),
          toggle('gamepad', 'Gamepad'),
          toggle('clipboard', 'Share clipboard'),
          toggle('pin_app', 'Pin streaming screen'),
          toggle('block_gestures', 'Block system gestures while streaming'),
        ]),
      ];
  @override
  Widget build(BuildContext context) => SafeArea(
          child: Column(children: [
        Expanded(
            child: !ready
                ? Center(
                    child: message.isEmpty
                        ? const CircularProgressIndicator()
                        : Text(message))
                : SingleChildScrollView(
                    padding: const EdgeInsets.all(16),
                    child: Center(
                        child: ConstrainedBox(
                            constraints: const BoxConstraints(maxWidth: 640),
                            child: AbsorbPointer(
                                absorbing: saving,
                                child: Form(
                                    key: form,
                                    child: Column(
                                        key: ValueKey(revision),
                                        crossAxisAlignment:
                                            CrossAxisAlignment.stretch,
                                        children: [
                                          if (!Platform.isAndroid)
                                            Padding(
                                                padding: const EdgeInsets.only(
                                                    bottom: 16),
                                                child: Text('SlateLink',
                                                    style: Theme.of(context)
                                                        .textTheme
                                                        .headlineSmall)),
                                          ...Platform.isAndroid
                                              ? android()
                                              : desktop(),
                                          TextButton.icon(
                                              onPressed: () => launchUrl(Uri.parse(
                                                  'https://github.com/polodry/rustdesk-slatelink/releases')),
                                              icon: const Icon(Icons.download),
                                              label: const Text(
                                                  'Fork releases on GitHub')),
                                        ]))))))),
        Padding(
            padding: const EdgeInsets.all(12),
            child: Row(children: [
              Expanded(child: Text(ready ? message : '')),
              TextButton(
                  onPressed: saving ? null : load, child: const Text('Reload')),
              const SizedBox(width: 8),
              FilledButton(
                  onPressed: saving || changes.isEmpty ? null : save,
                  child: const Text('Save')),
            ]))
      ]));
}

class TrustedDevices extends StatefulWidget {
  const TrustedDevices({super.key, this.request = SlateStore.trust});
  final Future<Config> Function(Config) request;
  @override
  State<TrustedDevices> createState() => _TrustedDevicesState();
}

class _TrustedDevicesState extends State<TrustedDevices> {
  List<String>? ids;
  bool busy = false;
  String? error;
  Future<void> refresh([String? id]) async {
    setState(() {
      busy = true;
      error = null;
    });
    try {
      if (id != null) await widget.request({'action': 'revoke', 'id': id});
      final result = await widget.request({'action': 'list'});
      ids = List<String>.from(result['devices']);
    } catch (_) {
      error = 'Could not verify access. Check the SlateLink agent and refresh.';
    } finally {
      if (mounted) setState(() => busy = false);
    }
  }

  Future<void> revoke(String id) async {
    final confirm = await showDialog<bool>(
        context: context,
        builder: (ctx) => AlertDialog(
                title: const Text('Revoke SlateLink access?'),
                content: Text(
                    'Disconnect grant ${id.substring(0, 8)} from SlateLink. RustDesk credentials and USB pairing remain unchanged.'),
                actions: [
                  TextButton(
                      onPressed: () => Navigator.pop(ctx, false),
                      child: const Text('Cancel')),
                  FilledButton(
                      onPressed: () => Navigator.pop(ctx, true),
                      child: const Text('Revoke access'))
                ]));
    if (mounted && confirm == true) await refresh(id);
  }

  @override
  Widget build(BuildContext context) => Card(
          child: Column(children: [
        TextButton.icon(
            onPressed: busy ? null : () => refresh(),
            icon: const Icon(Icons.shield_outlined),
            label: Text(ids == null
                ? 'Manage SlateLink access'
                : 'Refresh SlateLink access')),
        if (error != null) Text(error!),
        if (ids?.isEmpty == true) const Text('No saved SlateLink grants'),
        for (final id in ids ?? <String>[])
          ListTile(
              title: Text('Grant ${id.substring(0, 8)}'),
              trailing: TextButton(
                  onPressed: busy ? null : () => revoke(id),
                  child: const Text('Revoke')))
      ]));
}
