import 'dart:io';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/slatelink/devices.dart';
import 'package:flutter_hbb/slatelink/settings.dart';
import 'package:flutter_hbb/slatelink/store.dart';

void main() {
  test('only explicitly linked IDs and named Wi-Fi PCs use performance', () {
    final cfg = <String, dynamic>{
      'rustdesk_id': '123 456',
      'engine': 'auto',
      'use_usb': false
    };
    expect(usePerformance(cfg, '123456'), isFalse);
    cfg['pc_name'] = 'laptop';
    expect(usePerformance(cfg, '123456'), isTrue);
    expect(usePerformance(cfg, '123457'), isFalse);
    cfg['engine'] = 'standard';
    expect(usePerformance(cfg, '123456'), isFalse);
    expect(usePerformance({}, ''), isFalse);
  });
  test('save merges only edited keys and never overwrites malformed JSON',
      () async {
    final dir = await Directory.systemTemp.createTemp();
    addTearDown(() => dir.delete(recursive: true));
    final file = File('${dir.path}/config.json');
    await file.writeAsString('{"unrelated":3,"fps":60}');
    await SlateStore.writeFile(file, {'fps': 120});
    expect(await SlateStore.readFile(file), {'unrelated': 3, 'fps': 120});
    expect((await file.stat()).mode & 63, 0);
    await file.writeAsString('{');
    await expectLater(
        SlateStore.writeFile(file, {'fps': 90}), throwsFormatException);
    expect(await file.readAsString(), '{');
  });
  test('aligns unequal screens with a negative origin', () {
    final main = [-1920, 100, 1920, 1200], peer = [0, 0, 2304, 1440];
    expect(place(main, peer, 'left'), [-4224, 100]);
    expect(place(main, peer, 'right'), [0, 100]);
    expect(place(main, peer, 'above'), [-1920, -1340]);
    expect(place(main, peer, 'below'), [-1920, 1300]);
  });
  testWidgets('screen map preserves left and right positions', (tester) async {
    await tester.pumpWidget(const MaterialApp(
        home: Scaffold(
            body: ScreenMap([
      {
        'name': 'Left',
        'bbox': [-1920, 0, 1920, 1200],
        'me': true
      },
      {
        'name': 'Right',
        'bbox': [0, 0, 2304, 1440],
        'me': false
      },
    ]))));
    expect(tester.getCenter(find.text('Left')).dx,
        lessThan(tester.getCenter(find.text('Right')).dx));
  });
  testWidgets('Linux tab loads display and input controls', (tester) async {
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(
            body: SlateSettings(
                read: () async => {}, kvm: (_) async => {'devices': []}))));
    await tester.pump();
    expect(find.text('Display & placement'), findsOneWidget);
    await tester.ensureVisible(find.text('1280 × 800'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('1280 × 800'));
    await tester.pump();
    expect(find.text('1280'), findsOneWidget);
    expect(find.text('800'), findsOneWidget);
    expect(find.text('S Pen'), findsOneWidget);
    expect(find.text('Forward input'), findsOneWidget);
  });
}
