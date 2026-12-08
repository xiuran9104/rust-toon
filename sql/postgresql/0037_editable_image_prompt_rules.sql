-- 0037: Editable rows for the single-call image prompts.
--
-- The runtime used to keep these texts in code: what an image edit
-- keeps for each target type, how a storyboard image may use its
-- character references, and the style-extraction instruction. Each
-- row carries the built-in text and is inserted only when its key is
-- missing; an empty or deleted row makes the runtime fall back to the
-- built-in text again.

INSERT INTO toonflow.prompts (name, type, data, use_data, source_key)
SELECT '图片编辑保持要求（分镜图）', 'Agent 规则', $t37_imageEditPreservationStoryboard$保持人物身份、景别、机位、构图和叙事动作，只修正明确指定的内容$t37_imageEditPreservationStoryboard$, '图片编辑生图时追加在编辑指令后：编辑分镜图时必须保持不变的内容。', 'imageEditPreservationStoryboard'
WHERE NOT EXISTS (SELECT 1 FROM toonflow.prompts WHERE source_key = 'imageEditPreservationStoryboard');

INSERT INTO toonflow.prompts (name, type, data, use_data, source_key)
SELECT '图片编辑保持要求（角色）', 'Agent 规则', $t37_imageEditPreservationRole$严格保持人物身份、脸部五官、发型、年龄、体型和画风一致$t37_imageEditPreservationRole$, '图片编辑生图时追加在编辑指令后：编辑角色图时必须保持不变的内容。', 'imageEditPreservationRole'
WHERE NOT EXISTS (SELECT 1 FROM toonflow.prompts WHERE source_key = 'imageEditPreservationRole');

INSERT INTO toonflow.prompts (name, type, data, use_data, source_key)
SELECT '图片编辑保持要求（服装）', 'Agent 规则', $t37_imageEditPreservationCostume$严格保持同一套独立服装的版型、层次和未指定修改的细节，禁止加入人物或人体模特$t37_imageEditPreservationCostume$, '图片编辑生图时追加在编辑指令后：编辑服装图时必须保持不变的内容。', 'imageEditPreservationCostume'
WHERE NOT EXISTS (SELECT 1 FROM toonflow.prompts WHERE source_key = 'imageEditPreservationCostume');

INSERT INTO toonflow.prompts (name, type, data, use_data, source_key)
SELECT '图片编辑保持要求（场景）', 'Agent 规则', $t37_imageEditPreservationScene$保持原镜头构图、透视、空间关系和项目画风，只修改明确指定的环境内容$t37_imageEditPreservationScene$, '图片编辑生图时追加在编辑指令后：编辑场景图时必须保持不变的内容。', 'imageEditPreservationScene'
WHERE NOT EXISTS (SELECT 1 FROM toonflow.prompts WHERE source_key = 'imageEditPreservationScene');

INSERT INTO toonflow.prompts (name, type, data, use_data, source_key)
SELECT '图片编辑保持要求（道具）', 'Agent 规则', $t37_imageEditPreservationTool$保持道具轮廓、比例和结构，只修改明确指定的材质、状态或局部细节$t37_imageEditPreservationTool$, '图片编辑生图时追加在编辑指令后：编辑道具图时必须保持不变的内容。', 'imageEditPreservationTool'
WHERE NOT EXISTS (SELECT 1 FROM toonflow.prompts WHERE source_key = 'imageEditPreservationTool');

INSERT INTO toonflow.prompts (name, type, data, use_data, source_key)
SELECT '分镜图参考图规则', 'Agent 规则', $t37_storyboardImageReferenceRule$人物参考图只用于锁定身份、面容、体型和服装；必须严格执行分镜文字中为每个 @图N 指定的姿态、承托物、位置和朝向，不得继承人物设定图中的站姿、四视图或展示构图。$t37_storyboardImageReferenceRule$, '生成分镜图时追加在画面描述后，约定人物参考图的用途。', 'storyboardImageReferenceRule'
WHERE NOT EXISTS (SELECT 1 FROM toonflow.prompts WHERE source_key = 'storyboardImageReferenceRule');

INSERT INTO toonflow.prompts (name, type, data, use_data, source_key)
SELECT '画风提取指令', 'Agent 规则', $t37_assetStyleExtraction$综合分析图片共同画风，只输出一个括号包裹的中英文画风提示词，格式：(画风：中文描述, idiomatic English style prompt)。无法识别时输出无法描述。$t37_assetStyleExtraction$, '从参考图片归纳画风提示词时使用的系统指令。', 'assetStyleExtraction'
WHERE NOT EXISTS (SELECT 1 FROM toonflow.prompts WHERE source_key = 'assetStyleExtraction');
