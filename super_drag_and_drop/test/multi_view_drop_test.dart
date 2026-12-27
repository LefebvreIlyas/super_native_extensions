import 'dart:ui' as ui;

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
// ignore: depend_on_referenced_packages
import 'package:irondash_message_channel/irondash_message_channel.dart';
import 'package:super_drag_and_drop/super_drag_and_drop.dart';
// ignore: implementation_imports
import 'package:super_native_extensions/src/native/context.dart';

/// View of a secondary window.
class _SecondaryView extends TestFlutterView {
  _SecondaryView(TestFlutterView view)
      : super(
          view: view,
          platformDispatcher: view.platformDispatcher,
          display: view.display,
        );

  @override
  int get viewId => 100;

  @override
  void render(ui.Scene scene, {ui.Size? size}) {
    // The engine used for tests only knows the implicit view.
  }
}

void main() {
  const implicitViewId = 0;
  const secondaryViewId = 100;
  final macOS = TargetPlatformVariant.only(TargetPlatform.macOS);

  final context = superNativeExtensionsContext as MockMessageChannelContext;
  late Map<int, List<String>> registeredFormats;
  late List<String> log;
  var nextSessionId = 1;

  setUp(() {
    registeredFormats = {};
    log = [];
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
      const MethodChannel('dev.irondash.engine_context'),
      (call) async => 1,
    );
    context.registerMockMethodCallHandler('DragManager', (call) => null);
    context.registerMockMethodCallHandler('DropManager', (call) {
      if (call.method == 'registerDropFormats') {
        final arguments = call.arguments as Map;
        registeredFormats[arguments['viewId'] as int] =
            (arguments['formats'] as List).cast<String>();
      }
      return null;
    });
  });

  Future<Object?> sendDropEvent(
    String method, {
    required int sessionId,
    required int viewId,
  }) async {
    return await context.invokeMethod('DropManager', method, {
      'sessionId': sessionId,
      'viewId': viewId,
      'locationInView': {'x': 10.0, 'y': 10.0},
      'allowedOperations': ['copy'],
      'acceptedOperation': method == 'onPerformDrop' ? 'copy' : null,
      'items': [
        {'itemId': 1, 'formats': <String>[], 'localData': null},
      ],
      'reader': null,
    });
  }

  Widget region(
    String name, {
    Key? key,
    DataFormat format = Formats.plainText,
  }) {
    return DropMonitor(
      formats: const [],
      onDropOver: (event) => log.add('monitor over $name ${event.isInside}'),
      onDropLeave: (event) => log.add('monitor leave $name'),
      child: DropRegion(
        key: key,
        formats: [format],
        hitTestBehavior: HitTestBehavior.opaque,
        onDropOver: (event) => DropOperation.copy,
        onDropEnter: (event) => log.add('enter $name'),
        onDropLeave: (event) => log.add('leave $name'),
        onPerformDrop: (event) async => log.add('drop $name'),
        child: const SizedBox.expand(),
      ),
    );
  }

  Future<void> pumpViews(
    WidgetTester tester, {
    required Widget implicit,
    required Widget secondary,
  }) async {
    await tester.pumpWidget(
      wrapWithView: false,
      ViewCollection(
        views: [
          View(
            view: tester.view,
            child: MediaQuery.fromView(view: tester.view, child: implicit),
          ),
          View(
            view: _SecondaryView(tester.view),
            child: MediaQuery.fromView(view: tester.view, child: secondary),
          ),
        ],
      ),
    );
    await tester.pumpAndSettle();
  }

  testWidgets('formats are registered for the view of the region',
      (tester) async {
    await pumpViews(
      tester,
      implicit: region('implicit', format: Formats.png),
      secondary: region('secondary', format: Formats.fileUri),
    );

    expect(registeredFormats.keys, {implicitViewId, secondaryViewId});
    expect(registeredFormats[implicitViewId], contains('public.png'));
    expect(registeredFormats[secondaryViewId], contains('public.file-url'));
    expect(
      registeredFormats[secondaryViewId],
      isNot(contains('public.png')),
    );
  }, variant: macOS);

  testWidgets('region follows its formats to another view', (tester) async {
    final key = GlobalKey();
    final moving = region('moving', key: key, format: Formats.png);
    await pumpViews(
      tester,
      implicit: moving,
      secondary: const SizedBox(),
    );
    expect(registeredFormats[implicitViewId], contains('public.png'));

    await pumpViews(
      tester,
      implicit: const SizedBox(),
      secondary: moving,
    );
    expect(registeredFormats[implicitViewId], isEmpty);
    expect(registeredFormats[secondaryViewId], contains('public.png'));
  }, variant: macOS);

  testWidgets('drop is delivered to the view that it happens in',
      (tester) async {
    await pumpViews(
      tester,
      implicit: region('implicit'),
      secondary: region('secondary'),
    );

    final sessionId = nextSessionId++;
    final operation = await sendDropEvent(
      'onDropUpdate',
      sessionId: sessionId,
      viewId: secondaryViewId,
    );
    await sendDropEvent(
      'onPerformDrop',
      sessionId: sessionId,
      viewId: secondaryViewId,
    );
    await sendDropEvent(
      'onDropEnded',
      sessionId: sessionId,
      viewId: secondaryViewId,
    );

    expect(operation, 'copy');
    expect(log, [
      'enter secondary',
      'monitor over secondary true',
      'drop secondary',
      'leave secondary',
      'monitor leave secondary',
    ]);
  }, variant: macOS);

  testWidgets('drag leaves the previous view when it enters another one',
      (tester) async {
    await pumpViews(
      tester,
      implicit: region('implicit'),
      secondary: region('secondary'),
    );

    final sessionId = nextSessionId++;
    await sendDropEvent(
      'onDropUpdate',
      sessionId: sessionId,
      viewId: implicitViewId,
    );
    await sendDropEvent(
      'onDropUpdate',
      sessionId: sessionId,
      viewId: secondaryViewId,
    );

    expect(log, [
      'enter implicit',
      'monitor over implicit true',
      'leave implicit',
      'monitor leave implicit',
      'enter secondary',
      'monitor over secondary true',
    ]);

    await sendDropEvent(
      'onDropEnded',
      sessionId: sessionId,
      viewId: secondaryViewId,
    );
  }, variant: macOS);
}
