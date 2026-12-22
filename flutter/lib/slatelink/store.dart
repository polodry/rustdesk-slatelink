import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'package:flutter/services.dart';

typedef Config = Map<String, dynamic>;

class SlateStore {
  // Single-use request from the device picker. Ordinary RustDesk sessions
  // never inherit a previously saved engine preference.
  static Config? _pending;
  static Timer? _expiry;
  static set nextAuto(Config? request) {
    _expiry?.cancel();
    _pending = request;
    if (request != null) {
      _expiry = Timer(const Duration(seconds: 30), () => _pending = null);
    }
  }

  static Config? takeAuto(String id) {
    final request = _pending;
    nextAuto = null;
    return request != null && usePerformance(request, id) ? request : null;
  }

  static const channel = MethodChannel('slatelink/session');
  static File get config =>
      File('${Platform.environment['HOME']}/.config/slatelink/config.json');

  static Future<Config> read() async {
    if (Platform.isAndroid) {
      return await channel.invokeMapMethod<String, dynamic>('read') ?? {};
    }
    return readFile(config);
  }

  static Future<Config> readFile(File file) async {
    if (!await file.exists()) return {};
    return jsonDecode(await file.readAsString()) as Config;
  }

  static Future<void> save(Config changes) async {
    if (changes.isEmpty) return;
    if (Platform.isAndroid) {
      await channel.invokeMethod<void>('save', changes);
    } else {
      await writeFile(config, changes);
    }
  }

  static Future<void> writeFile(File file, Config changes) async {
    await file.parent.create(recursive: true);
    final dir = await file.parent.createTemp('.slate-');
    try {
      final updated = await readFile(file)
        ..addAll(changes);
      final temp = File('${dir.path}/settings');
      await temp.writeAsString(
          const JsonEncoder.withIndent('  ').convert(updated),
          flush: true);
      final mode = await Process.run('chmod', ['600', temp.path]);
      if (mode.exitCode != 0) {
        throw const FileSystemException('Cannot protect settings');
      }
      await temp.rename(file.path);
    } finally {
      await dir.delete(recursive: true);
    }
  }

  static Future<Config> kvm(Config request) => _local('slatelink-kvm', request);
  static Future<Config> trust(Config request) =>
      _local('rustlink-trust', request);

  static Future<Config> _local(String name, Config request) async {
    const timeout = Duration(seconds: 2);
    final path = '${Platform.environment['XDG_RUNTIME_DIR']}/$name.sock';
    final socket = await Socket.connect(
        InternetAddress(path, type: InternetAddressType.unix), 0,
        timeout: timeout);
    try {
      socket.writeln(jsonEncode(request));
      await socket.flush();
      final line = await socket
          .cast<List<int>>()
          .transform(utf8.decoder)
          .transform(const LineSplitter())
          .first
          .timeout(timeout);
      final result = jsonDecode(line) as Config;
      if (result['ok'] != true) {
        throw StateError(result['error'] ?? 'Device sharing unavailable');
      }
      return result;
    } finally {
      socket.destroy();
    }
  }
}

bool usePerformance(Config values, String id) {
  final linked = (values['rustdesk_id'] as String? ?? '').replaceAll(' ', '');
  return linked.isNotEmpty &&
      linked == id.replaceAll(' ', '') &&
      (values['engine'] == 'auto' ||
          (values['engine'] == 'performance' &&
              (values['pc_name'] as String? ?? '').trim().isNotEmpty));
}
