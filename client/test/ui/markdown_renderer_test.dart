import 'package:agent_code_client_app/ui/app_theme.dart';
import 'package:agent_code_client_app/ui/markdown_renderer.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';

void main() {
  // The chat transcript has always been selectable. The heading and body
  // inherit buildAppTheme, including in dark mode and while streaming.
  for (final brightness in Brightness.values) {
    testWidgets('selectable Markdown inherits the $brightness chat theme',
        (tester) async {
      final theme = buildAppTheme(brightness);
      await tester.pumpWidget(MaterialApp(
        theme: theme,
        home: const Scaffold(
          body: MarkdownRenderer(
            content: '# Notes\n\nRead the [guide](https://example.com).',
            streaming: true,
          ),
        ),
      ));
      await tester.pumpAndSettle();
      final inherited = Theme.of(tester.element(find.byType(MarkdownRenderer)));
      final fields = tester.widgetList<EditableText>(find.byType(EditableText));
      final heading = fields.singleWhere((f) => f.controller.text == 'Notes');
      final paragraph =
          fields.singleWhere((f) => f.controller.text == 'Read the guide.');
      expect(heading.readOnly, isTrue);
      expect(paragraph.readOnly, isTrue);
      final headingSpan = heading.controller.buildTextSpan(
        context: tester.element(find.byWidget(heading)),
        style: heading.style,
        withComposing: false,
      );
      final first =
          headingSpan.getSpanForPosition(const TextPosition(offset: 0));
      expect(first?.style?.color, inherited.textTheme.headlineSmall?.color);
      expect(
          first?.style?.fontSize, inherited.textTheme.headlineSmall?.fontSize);
    });
  }
}
