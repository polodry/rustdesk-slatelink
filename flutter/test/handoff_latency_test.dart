import 'dart:async';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/sba3/handoff.dart';
import 'package:flutter_hbb/sba3/store.dart';

void main() {
  testWidgets(
      'a ready authenticated desktop switches within 300 ms of its first frame',
      (tester) async {
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    final messenger = tester.binding.defaultBinaryMessenger;
    var started = false;
    messenger.setMockMethodCallHandler(Sba3Store.channel, (call) async {
      if (call.method == 'start') {
        started = true;
        return false;
      }
      return 'ready';
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(Sba3Store.channel, null));
    await tester.pumpWidget(const MaterialApp(home: Scaffold()));
    final session = Sba3Handoff(
        tester.element(find.byType(Scaffold)), '123456789', 'pc', () => true,
        read: () async =>
            {'engine': 'auto', 'rustdesk_id': '123456789', 'pc_name': 'pc'})
      ..start();
    addTearDown(session.stop);
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 300));
    expect(started, isTrue);
  });

  testWidgets('revoking consent while preparing prevents a late launch',
      (tester) async {
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    final messenger = tester.binding.defaultBinaryMessenger;
    final pending = Completer<String>();
    var allowed = true;
    var probes = 0;
    var started = false;
    messenger.setMockMethodCallHandler(Sba3Store.channel, (call) async {
      if (call.method == 'start') {
        started = true;
        return false;
      }
      if (++probes == 1) return 'ready';
      return pending.future;
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(Sba3Store.channel, null));
    await tester.pumpWidget(const MaterialApp(home: Scaffold()));
    final session = Sba3Handoff(
        tester.element(find.byType(Scaffold)), '123456789', 'pc', () => allowed,
        read: () async =>
            {'engine': 'auto', 'rustdesk_id': '123456789', 'pc_name': 'pc'})
      ..start();
    addTearDown(session.stop);
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 300));
    allowed = false;
    pending.complete('ready');
    await tester.pump();
    expect(started, isFalse);
  });
}
