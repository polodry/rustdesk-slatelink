import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/slatelink/enrollment.dart';
import 'package:flutter_hbb/slatelink/store.dart';

class FakeSession implements InvitationTransfer {
  final stream = StreamController<String>();
  bool secure = true, direct = true, closed = false;
  String host = 'desk';
  int downloads = 0;
  String? path;
  bool reused = false;
  void event(Map<String, String> e) => stream.add(jsonEncode(e));
  @override
  Stream<String> open(String id) {
    reused = id == '123456789';
    event(
        {'name': 'connection_ready', 'secure': '$secure', 'direct': '$direct'});
    event({
      'name': 'peer_info',
      'platform': 'Linux',
      'hostname': host,
      'username': 'person'
    });
    return stream.stream;
  }

  @override
  Future<void> download(int job, String from, String to) async {
    downloads++;
    path = from;
    event({'name': 'job_done', 'id': '$job'});
  }

  @override
  Future<void> close() async {
    closed = true;
    await stream.close();
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  for (final scenario in [
    'success',
    'revoked',
    'wrong host',
    'insecure',
    'relay',
    'locked',
    'cancelled',
    'USB'
  ]) {
    test('RustDesk enrollment $scenario', () async {
      final api = FakeSession();
      if (scenario == 'wrong host') api.host = 'other';
      if (scenario == 'insecure') api.secure = false;
      if (scenario == 'relay') api.direct = false;
      final dir = await Directory.systemTemp.createTemp();
      addTearDown(() => dir.delete(recursive: true));
      final pair = RustDeskEnrollment(api, 'person',
          temporaryDirectory: () async => dir);
      final messenger =
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
      var live = true;
      final calls = <String>[];
      messenger.setMockMethodCallHandler(SlateStore.channel, (call) async {
        calls.add(call.method);
        if (call.method == 'verifyRustDesk') {
          if (scenario == 'revoked') live = false;
          if (scenario == 'cancelled') pair.cancel();
          return scenario == 'locked' ? 'locked' : 'ready';
        }
        return call.method == 'commitRustDesk' ? true : null;
      });
      addTearDown(
          () => messenger.setMockMethodCallHandler(SlateStore.channel, null));
      final result = await pair.pair({
        'rustdesk_id': '123 456 789',
        'pc_name': 'desk',
        'use_usb': scenario == 'USB'
      }, () => live);
      expect(result == 'paired', scenario == 'success');
      expect(calls.contains('commitRustDesk'), scenario == 'success');
      expect(api.closed, scenario != 'USB');
      expect(api.reused, scenario != 'USB');
      expect(
          api.downloads,
          ['wrong host', 'relay', 'insecure', 'USB'].contains(scenario)
              ? 0
              : 1);
      if (api.downloads > 0) {
        expect(api.path, '/home/person/.config/slatelink/rustlink-invite');
      }
      expect(await dir.list().isEmpty, isTrue);
    });
  }
}
