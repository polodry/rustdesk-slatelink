import 'dart:async';
import 'dart:convert';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'store.dart';
import 'enrollment.dart';
import 'profiles.dart';
import 'settings.dart';

/// Created by the remote page only after RustDesk has delivered an image.
/// Keep the authorized session open so fallback does not require a new login.
class SlateHandoff {
  SlateHandoff(this.context, this.id, this.hostname, this.authorized,
      {this.read = SlateStore.read, this.enrollment});
  final RustDeskEnrollment? enrollment;
  bool _tried = false;
  final Future<Config> Function() read;
  final BuildContext context;
  final String id, hostname;
  final bool Function() authorized;
  Timer? _timer;
  bool _closed = false, _active = false;
  int _waiting = 0, _ready = 0, _misses = 0;

  void stop() {
    _closed = true;
    enrollment?.cancel();
    _timer?.cancel();
    if (_active) unawaited(SlateStore.channel.invokeMethod<void>('stop'));
  }

  void start() => unawaited(_check());
  void _later(int seconds) {
    if (!_closed) _timer = Timer(Duration(seconds: seconds), _check);
  }

  Future<void> _check() async {
    if (_closed || !context.mounted) return;
    // The first frame can precede the Wayland input consent dialog.
    if (!authorized()) {
      if (++_waiting < 30) _later(2);
      return;
    }
    if (WidgetsBinding.instance.lifecycleState != AppLifecycleState.resumed) {
      _later(3);
      return;
    }
    try {
      final prefs = {...await read()};
      if ((prefs['pc_name'] ?? '').toString().trim().isEmpty) {
        prefs['pc_name'] = hostname;
      }
      if (_closed || !context.mounted || !authorized()) return;
      if (!usePerformance(prefs, id) ||
          hostname.isEmpty ||
          (prefs['pc_name'] ?? '').toString().toLowerCase() !=
              hostname.toLowerCase()) return;
      final state =
          await SlateStore.channel.invokeMethod<String>('prepare', prefs);
      if (_closed || !context.mounted || !authorized()) return;
      if (state == 'unpaired' &&
          !_tried &&
          enrollment != null &&
          prefs['use_usb'] != true) {
        _tried = true;
        bool live() =>
            !_closed &&
            context.mounted &&
            authorized() &&
            WidgetsBinding.instance.lifecycleState == AppLifecycleState.resumed;
        final result = await enrollment!.pair(prefs, live);
        if (!live()) return;
        if (result == 'locked') {
          _tried = false;
          _later(15);
          return;
        }
        if (result == 'paired') {
          _later(1);
          final pcs = savedPCs(await SlateStore.read());
          for (final pc in pcs) {
            if (pc['rustdesk_id'] == prefs['rustdesk_id'] &&
                (pc['pc_name'] ?? '') == '') {
              pc['pc_name'] = hostname;
              await SlateStore.save({'profiles': jsonEncode(pcs)});
              break;
            }
          }
        } else {
          ScaffoldMessenger.maybeOf(context)?.showSnackBar(const SnackBar(
              content: Text(
                  'Staying on RustDesk. SlateLink pairing needs an updated agent, file transfer and a local network connection.')));
        }
        return;
      }
      if (state != 'ready') {
        _ready = 0;
        if (state == 'locked' || ++_misses < 3) _later(4);
        return;
      }
      _misses = 0;
      if (++_ready < 2) {
        _timer = Timer(const Duration(milliseconds: 150), _check);
        return;
      }
      if (WidgetsBinding.instance.lifecycleState != AppLifecycleState.resumed) {
        _later(3);
        return;
      }
      _active = true;
      final ended = await SlateSettings.launch(context, fallback: true);
      _active = false;
      // Back means the user explicitly chose RustDesk. Only retry after a lock.
      if (!ended && !_closed && authorized() && prefs['engine'] == 'auto') {
        _ready = 0;
        final status =
            await SlateStore.channel.invokeMethod<String>('probe', hostname);
        if (status == 'locked') _later(4);
      }
    } on PlatformException catch (e) {
      debugPrint('SlateLink handoff unavailable: ${e.code}');
    }
  }
}
