import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/sba3/profiles.dart';
import 'package:flutter_hbb/sba3/store.dart';

void main() {
  const pc = {'pc_name': 'fedora', 'rustdesk_id': '123456789'};
  testWidgets(
      'locked PC requires consent before switching from Local to Remote',
      (tester) async {
    final connected = <String>[];
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(
        Sba3Store.channel, (call) async => 'locked');
    addTearDown(
        () => messenger.setMockMethodCallHandler(Sba3Store.channel, null));
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(body: StreamActions(pc: pc, connect: connected.add))));
    await tester.tap(find.text('Local'));
    await tester.pumpAndSettle();
    expect(connected, isEmpty);
    expect(find.textContaining('locked'), findsOneWidget);
    await tester.tap(find.text('Use Remote'));
    await tester.pumpAndSettle();
    expect(connected, ['123456789']);
    expect(Sba3Store.takeAuto('123456789'), isNull);
  });

  testWidgets('remember the selected engine only on the matching PC',
      (tester) async {
    final prefs = <String, dynamic>{};
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(Sba3Store.channel, (call) async {
      if (call.method == 'save') {
        prefs.addAll(Map<String, dynamic>.from(call.arguments));
      }
      return prefs;
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(Sba3Store.channel, null));
    Future<void> show(Config device) async {
      await tester.pumpWidget(MaterialApp(
          home: Scaffold(
              body: StreamActions(
                  key: UniqueKey(), pc: device, connect: (_) {}))));
      await tester.pumpAndSettle();
    }

    await show(pc);
    await tester.tap(find.text('Remote'));
    await tester.pumpAndSettle();
    await show({'rustdesk_id': '987654321', 'pc_name': 'fedora'});
    expect(find.widgetWithText(FilledButton, 'Auto'), findsOneWidget);
    await show(pc);
    expect(find.widgetWithText(FilledButton, 'Remote'), findsOneWidget);
  });

  testWidgets("tapping a card uses its saved engine", (tester) async {
    final connected = <String>[];
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(Sba3Store.channel, (call) async {
      if (call.method == "read") {
        await Future.delayed(const Duration(milliseconds: 50));
        return {"stream_modes": r'{"[\"123456789\",\"fedora\"]":"standard"}'};
      }
      return null;
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(Sba3Store.channel, null));
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(
            body: StreamActions(
      pc: pc,
      connect: connected.add,
      header: const Text("fedora"),
    ))));
    await tester.tap(find.text("fedora"));
    await tester.pump(const Duration(milliseconds: 150));
    await tester.pumpAndSettle();
    expect(connected, ["123456789"]);
    expect(Sba3Store.takeAuto("123456789"), isNull);
  });

  testWidgets('an abandoned Auto request cannot affect a later ordinary login',
      (tester) async {
    Sba3Store.nextAuto = {...pc, 'engine': 'auto'};
    await tester.pump(const Duration(seconds: 31));
    expect(Sba3Store.takeAuto('123456789'), isNull);
  });

  testWidgets(
      'Auto starts a verified nearby PC without needing the public server',
      (tester) async {
    final connected = <String>[];
    var live = false;
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(Sba3Store.channel, (call) async {
      switch (call.method) {
        case 'read':
          return <String, dynamic>{};
        case 'prepare':
          return call.arguments['engine'] == 'auto' ? 'ready' : 'unpaired';
        case 'start':
          live = true;
          return false;
        default:
          return null;
      }
    });
    addTearDown(() {
      Sba3Store.nextAuto = null;
      messenger.setMockMethodCallHandler(Sba3Store.channel, null);
    });
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(body: StreamActions(pc: pc, connect: connected.add))));
    await tester.tap(find.text('Auto'));
    await tester.pumpAndSettle();
    expect(live, isTrue);
    expect(connected, isEmpty);
  });
}
