import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:path_provider/path_provider.dart';
import 'store.dart';

abstract interface class InvitationTransfer {
  Stream<String>? open(String id);
  Future<void> download(int job, String path, String target);
  Future<void> close();
}

/// The normal RustDesk file session enforces the host's file-transfer policy.
/// Reuse the opaque connection token only in memory. Neither password nor
/// invitation contents travel over the Flutter method channel.
class RustDeskEnrollment {
  RustDeskEnrollment(this.transfer, this.username,
      {this.temporaryDirectory = getTemporaryDirectory});
  final InvitationTransfer transfer;
  final Future<Directory> Function() temporaryDirectory;
  final String username;
  final _cancel = Completer<bool>();
  void cancel() {
    if (!_cancel.isCompleted) _cancel.complete(false);
  }

  Future<bool> _receive(
      String id, String host, String target, bool Function() allowed) async {
    if (!allowed()) return false;
    final events = transfer.open(id);
    if (events == null) return false;
    StreamSubscription? subscription;
    try {
      final done = Completer<bool>();
      void finish(bool ok) {
        if (!done.isCompleted) done.complete(ok);
      }

      bool secure = false, requested = false;
      const job = 1;
      subscription = events.listen((event) {
        if (done.isCompleted || _cancel.isCompleted) return;
        if (!allowed()) return finish(false);
        try {
          if (event == 'close') return finish(false);
          final e = jsonDecode(event) as Map;
          if (const [
            'connection_ready',
            'peer_info',
            'job_error',
            'job_done',
            'confirm_override_file',
            'msgbox'
          ].contains(e['name'])) {
            debugPrint("RustLink enrollment event: ${e['name']}");
          }
          switch (e['name']) {
            case 'connection_ready':
              // RustDesk can select a relay even on the same Wi-Fi. The
              // invitation still requires a signed local agent challenge.
              if (secure || e['secure'] != 'true') {
                return finish(false);
              }
              secure = true;
              break;
            case 'peer_info':
              if (!secure ||
                  requested ||
                  e['platform'] != 'Linux' ||
                  e['username'] != username ||
                  e['hostname']?.toString().toLowerCase() !=
                      host.toLowerCase()) {
                return finish(false);
              }
              requested = true;
              unawaited(transfer
                  .download(
                      job,
                      '/home/$username/.config/slatelink/rustlink-invite',
                      target)
                  .catchError((_) => finish(false)));
              break;
            case 'job_done':
              finish(secure && requested && e['id'] == '$job');
              break;
            case 'job_error':
            case 'confirm_override_file':
              finish(false);
              break;
            case 'msgbox':
              if (e['type'] != 'success' && e['type'] != 'connecting') {
                finish(false);
              }
              break;
          }
        } catch (_) {
          finish(false);
        }
      }, onError: (_) => finish(false), onDone: () => finish(false));
      return await Future.any([done.future, _cancel.future])
          .timeout(const Duration(seconds: 18), onTimeout: () => false);
    } finally {
      // Both cleanup operations can depend on native stream shutdown. Start
      // both before waiting, and never stall a completed job on that handshake.
      try {
        await Future.wait<void>([
          Future.sync(transfer.close),
          if (subscription != null) Future.sync(subscription.cancel),
        ]).timeout(const Duration(seconds: 1));
      } catch (error) {
        debugPrint('RustLink enrollment cleanup: ${error.runtimeType}');
      }
    }
  }

  Future<String> pair(Config prefs, bool Function() live) async {
    final id = (prefs['rustdesk_id'] ?? '').toString().replaceAll(' ', '');
    final host = prefs['pc_name'].toString();
    bool allowed() => !_cancel.isCompleted && live();
    if (!allowed() ||
        !RegExp(r'^[0-9]{6,16}$').hasMatch(id) ||
        !RegExp(r'^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$').hasMatch(username) ||
        username == 'root' ||
        host.isEmpty ||
        prefs['use_usb'] == true) return 'unavailable';
    Directory? dir;
    try {
      dir = await (await temporaryDirectory()).createTemp('rustlink-');
      final target = '${dir.path}/invite';
      final received = await _receive(id, host, target, allowed);
      debugPrint(
          'RustLink enrollment transfer: $received, live: ${allowed()}, ticket file: ${await File(target).exists()}');
      if (!received || !allowed()) {
        return 'unavailable';
      }
      final state = await SlateStore.channel.invokeMethod<String>(
          'verifyRustDesk', {...prefs, 'rustdesk_id': id, 'invite': target});
      debugPrint('RustLink enrollment probe: $state');
      if (!allowed() || state != 'ready') {
        return state == 'locked' ? 'locked' : 'unavailable';
      }
      final ok = await SlateStore.channel.invokeMethod<bool>(
          'commitRustDesk', {'pc_name': host, 'rustdesk_id': id});
      return ok == true ? 'paired' : 'unavailable';
    } catch (error) {
      debugPrint('RustLink enrollment failed: ${error.runtimeType}');
      return 'unavailable';
    } finally {
      if (dir != null) {
        try {
          await dir.delete(recursive: true);
        } on FileSystemException {/* already removed */}
      }
      await SlateStore.channel.invokeMethod<void>('discardRustDesk');
    }
  }
}
