import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { displayName, productName, productNameEn } from '../src/lib/product';

const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

describe('网页端显示名称', () => {
  it('index.html 的标题与产品名常量一致', () => {
    expect(html).toContain(`<title>${productName}</title>`);
  });

  it('产品名既含中文也含品牌名', () => {
    // 备案的网站名称需要体现个人主体，同时保留一个可识别的词。
    expect(productName).toMatch(/[\u4e00-\u9fa5]/);
    expect(productName).toContain('Agent');
    expect(productName).toContain('Wiki');
  });

  it('英文界面的名称不含中文字符', () => {
    expect(productNameEn).not.toMatch(/[\u3400-\u9fff]/);
  });

  it('产品名不包含机构化或经营性词汇', () => {
    for (const word of ['公司', '集团', '中心', '商城', '官网', '协会', '平台']) {
      expect(productName).not.toContain(word);
    }
  });
});
